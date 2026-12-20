//! Stackful native-to-guest calls. A continuation follows the actual guest
//! thread, not Rust's call stack, so the existing scheduler can park the callback.

use super::{CpuState, ExecError, Machine, EXIT_SENTINEL};
use crate::stubs::{GuestCallback, GuestCallbackResult, GuestCallbackReturn};
use std::collections::BTreeMap;

pub(super) const CALLBACK_RETURN: u64 = EXIT_SENTINEL - 16;
const MAX_DEPTH: usize = 8;
const MAX_CHAIN: u8 = 64;
const MAX_STEPS: u32 = 1_000_000;
const MAX_SCRATCH: usize = 8;

struct Frame {
    caller: CpuState,
    return_pc: u64,
    request: GuestCallback,
    scratch: Vec<u64>,
    calls_left: u8,
    steps_left: u32,
}

#[derive(Default)]
pub(super) struct GuestCallbacks(BTreeMap<u64, Vec<Frame>>);

impl GuestCallbacks {
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    fn owns_scratch(&self, base: u64) -> bool {
        self.0
            .values()
            .flatten()
            .any(|frame| frame.scratch.contains(&base))
    }

    fn charge(&mut self, thread: u64, pc: u64) -> Result<(), ExecError> {
        if let Some(frames) = self.0.get_mut(&thread) {
            for frame in frames {
                frame.steps_left =
                    frame
                        .steps_left
                        .checked_sub(1)
                        .ok_or(ExecError::GuestCallback {
                            pc,
                            reason: "callback step limit reached",
                        })?;
            }
        }
        Ok(())
    }
}

impl Machine {
    pub(super) fn step(&mut self) -> Result<Option<i64>, ExecError> {
        let pc = self.cpu.pc;
        if self.guest_callbacks.0.is_empty() && pc != CALLBACK_RETURN {
            return self.step_instruction();
        }

        let thread = self.threads.current_id();
        let result = if pc == CALLBACK_RETURN {
            self.finish_guest_callback(thread).map(|()| None)
        } else if pc == EXIT_SENTINEL && self.active_has_guest_callback() {
            Err(ExecError::GuestCallback {
                pc,
                reason: "callback escaped to the process exit address",
            })
        } else {
            // Charge actual active steps, including native dispatch, to every
            // nested ancestor. Other threads' clocks and steps do not enter
            // this per-invocation budget; the machine budget still applies.
            self.guest_callbacks
                .charge(thread, pc)
                .and_then(|()| self.step_instruction())
        };
        if !matches!(&result, Ok(None)) {
            self.unwind_active_guest_callbacks();
        }
        result
    }

    pub(super) fn active_has_guest_callback(&self) -> bool {
        self.guest_callbacks
            .0
            .contains_key(&self.threads.current_id())
    }

    pub(super) fn begin_guest_callback(
        &mut self,
        mut request: GuestCallback,
        return_pc: u64,
    ) -> Result<(), ExecError> {
        let thread = self.threads.current_id();
        let depth = self.guest_callbacks.0.get(&thread).map_or(0, Vec::len);
        let reason = if self.sorting {
            Some("callback from the legacy sort trampoline is unsupported")
        } else if depth >= MAX_DEPTH {
            Some("callback depth limit reached")
        } else {
            self.guest_callback_invalid(&request, 0)
        };
        if let Some(reason) = reason {
            self.release_unclaimed_callback_scratch(&request.scratch);
            return Err(ExecError::GuestCallback {
                pc: self.cpu.pc,
                reason,
            });
        }

        let caller = self.cpu.clone();
        let scratch = std::mem::take(&mut request.scratch);
        self.install_guest_callback(&request);
        self.guest_callbacks
            .0
            .entry(thread)
            .or_default()
            .push(Frame {
                caller,
                return_pc,
                request,
                scratch,
                calls_left: MAX_CHAIN - 1,
                steps_left: MAX_STEPS,
            });
        Ok(())
    }

    fn finish_guest_callback(&mut self, thread: u64) -> Result<(), ExecError> {
        let Some(frame) = self
            .guest_callbacks
            .0
            .get(&thread)
            .and_then(|frames| frames.last())
        else {
            return Err(ExecError::GuestCallback {
                pc: CALLBACK_RETURN,
                reason: "callback return with no active frame",
            });
        };
        let returned = GuestCallbackReturn {
            x: self.cpu.x[..8].try_into().unwrap(),
            fp: self.cpu.fp[..8].try_into().unwrap(),
        };
        let caller_pc = frame.caller.pc;
        let result = (frame.request.resume)(returned, &mut self.memory);
        match result {
            GuestCallbackResult::Return(value) => {
                let frames = self.guest_callbacks.0.get_mut(&thread).unwrap();
                let frame = frames.pop().unwrap();
                if frames.is_empty() {
                    self.guest_callbacks.0.remove(&thread);
                }
                self.restore_callback_caller(frame.caller);
                self.cpu.x[0] = value;
                self.cpu.pc = frame.return_pc;
                for base in frame.scratch {
                    self.memory.release_scratch(base);
                }
            }
            GuestCallbackResult::Call(mut request) => {
                let reason = if frame.calls_left == 0 {
                    Some("callback chain limit reached")
                } else {
                    self.guest_callback_invalid(&request, frame.scratch.len())
                };
                if let Some(reason) = reason {
                    self.release_unclaimed_callback_scratch(&request.scratch);
                    return Err(ExecError::GuestCallback {
                        pc: caller_pc,
                        reason,
                    });
                }
                let caller = frame.caller.clone();
                self.restore_callback_caller(caller);
                self.install_guest_callback(&request);
                let frame = self
                    .guest_callbacks
                    .0
                    .get_mut(&thread)
                    .unwrap()
                    .last_mut()
                    .unwrap();
                frame.scratch.append(&mut request.scratch);
                frame.request = request;
                frame.calls_left -= 1;
            }
            GuestCallbackResult::Fail(reason) => {
                return Err(ExecError::GuestCallback {
                    pc: caller_pc,
                    reason,
                });
            }
        }
        Ok(())
    }

    fn guest_callback_invalid(
        &self,
        request: &GuestCallback,
        owned: usize,
    ) -> Option<&'static str> {
        let address = request.addr;
        if address == 0
            || address % 4 != 0
            || matches!(address, EXIT_SENTINEL | CALLBACK_RETURN)
            || (!self.memory.is_mapped(address, 4) && self.stub_for_addr(address).is_none())
        {
            return Some("invalid guest callback address");
        }
        if request.scratch.len() > MAX_SCRATCH - owned {
            return Some("callback scratch limit reached");
        }
        for (i, &base) in request.scratch.iter().enumerate() {
            if !self.memory.is_scratch_base(base)
                || request.scratch[..i].contains(&base)
                || self.guest_callbacks.owns_scratch(base)
            {
                return Some("invalid or already owned callback scratch");
            }
        }
        None
    }

    fn release_unclaimed_callback_scratch(&mut self, scratch: &[u64]) {
        for &base in scratch {
            if !self.guest_callbacks.owns_scratch(base) {
                self.memory.release_scratch(base);
            }
        }
    }

    fn install_guest_callback(&mut self, request: &GuestCallback) {
        self.cpu.pc = request.addr;
        self.cpu.x[30] = CALLBACK_RETURN;
        self.cpu.x[..8].copy_from_slice(&request.args);
        self.cpu.fp[..8].copy_from_slice(&request.fp_args);
        self.cpu.fp_hi[..8].fill(0);
        self.memory.reservation = None;
    }

    fn restore_callback_caller(&mut self, caller: CpuState) {
        let fp_environment = self.cpu.fp_environment;
        self.cpu = caller;
        self.cpu.fp_environment = fp_environment;
        self.memory.reservation = None;
    }

    pub(super) fn discard_worker_guest_callbacks(&mut self, thread: u64) {
        if let Some(frames) = self.guest_callbacks.0.remove(&thread) {
            for frame in frames.into_iter().rev() {
                for base in frame.scratch {
                    self.memory.release_scratch(base);
                }
            }
        }
    }

    pub(super) fn unwind_active_guest_callbacks(&mut self) {
        let thread = self.threads.current_id();
        let Some(frames) = self.guest_callbacks.0.remove(&thread) else {
            return;
        };
        self.threads.discard_callback_wait();
        self.restore_callback_caller(frames[0].caller.clone());
        for frame in frames.into_iter().rev() {
            for base in frame.scratch {
                self.memory.release_scratch(base);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::stubs::{GuestCallback, GuestCallbackResult, StubOutcome, MACH_TASK_SELF_PORT};
    use crate::{
        stub_handler, CpuState, ExecError, GuestMemory, Machine, ResolvedImport, StubRegistry,
        EXIT_SENTINEL,
    };

    const PC: u64 = 0x1000;
    const GP_FP: u64 = 0x1100;
    const ECHO: u64 = 0x1140;
    const NEST: u64 = 0x1180;
    const WORKER: u64 = 0x1200;
    const WAIT_GUEST: u64 = 0x1240;
    const SIGNAL_GUEST: u64 = 0x1280;
    const FAULT: u64 = 0x12c0;
    const LOOP: u64 = 0x1300;
    const FLAG: u64 = 0x1400;
    const HANDLE: u64 = 0x1410;
    const PORT_SLOT: u64 = 0x1420;
    const STACK: u64 = 0x3000;
    const OUTER: u64 = 0x1900;
    const INNER: u64 = 0x1910;
    const WAIT: u64 = 0x1920;
    const SIGNAL: u64 = 0x1930;

    fn branch(pc: u64, target: u64, link: bool) -> u32 {
        (if link { 0x9400_0000 } else { 0x1400_0000 }) | ((target - pc) / 4) as u32
    }

    fn machine(stubs: StubRegistry) -> Machine {
        let mut mem = GuestMemory::new();
        mem.map_region(PC, STACK - PC);
        for (start, words) in [
            (
                GP_FP,
                vec![
                    0xfd00_0000, // str d0,[x0]
                    0x5280_00e9, // mov w9,#7
                    0x5280_0540, // mov w0,#42
                    0xd65f_03c0, // ret
                ],
            ),
            (ECHO, vec![0xd65f_03c0]), // ret, leaving x0 unchanged.
            (
                NEST,
                vec![
                    0xa9bf_7bf3, // stp x19,x30,[sp,#-16]!
                    0xaa00_03f3, // mov x19,x0
                    branch(NEST + 8, INNER, true),
                    0xf900_0260, // str x0,[x19]
                    0xa8c1_7bf3, // ldp x19,x30,[sp],#16
                    0xd65f_03c0, // ret
                ],
            ),
            (WORKER, vec![branch(WORKER, INNER, false)]),
            (WAIT_GUEST, vec![branch(WAIT_GUEST, WAIT, false)]),
            (SIGNAL_GUEST, vec![branch(SIGNAL_GUEST, SIGNAL, false)]),
            (FAULT, vec![0xf940_0000]), // ldr x0,[x0]
            (LOOP, vec![0x1400_0000]),  // b .
        ] {
            for (i, word) in words.into_iter().enumerate() {
                mem.write_u32(start + 4 * (i as u64), word).unwrap();
            }
        }
        let imports = [
            ("_outer", OUTER),
            ("_inner", INNER),
            ("_semaphore_wait", WAIT),
            ("_semaphore_signal", SIGNAL),
        ]
        .into_iter()
        .map(|(name, stub_addr)| ResolvedImport {
            known: stubs.has_handler(name),
            name: name.into(),
            library: None,
            stub_addr,
        })
        .collect();
        let mut machine = Machine::new(CpuState::new(OUTER, STACK), mem, stubs, imports);
        machine.cpu.x[30] = EXIT_SENTINEL;
        machine
    }

    #[test]
    fn stub_callbacks_chain_integer_and_float_results_and_release_scratch_at_return() {
        let mut stubs = StubRegistry::with_builtins();
        stubs.register(
            "outer",
            stub_handler(|a, mem, _| {
                let scratch = mem.allocate_scratch(16).unwrap();
                mem.write_u64(FLAG, scratch).unwrap();
                let original = a.args[0];
                StubOutcome::GuestCallback(
                    GuestCallback::new(GP_FP, [scratch, 0, 0, 0, 0, 0, 0, 0], move |ret, mem| {
                        assert_eq!(ret.x[0], 42);
                        assert_eq!(ret.fp[0], 3.25f64.to_bits());
                        assert_eq!(mem.read_u64(scratch).unwrap(), ret.fp[0]);
                        GuestCallbackResult::Call(GuestCallback::new(
                            ECHO,
                            [ret.x[0] + original, 0, 0, 0, 0, 0, 0, 0],
                            move |ret, mem| {
                                assert_eq!(mem.read_u64(scratch).unwrap(), 3.25f64.to_bits());
                                GuestCallbackResult::Return(ret.x[0])
                            },
                        ))
                    })
                    .with_fp_args([3.25f64.to_bits(), 0, 0, 0, 0, 0, 0, 0])
                    .with_scratch(scratch),
                )
            }),
        );
        let mut m = machine(stubs);
        m.cpu.x[0] = 9;
        m.cpu.x[9] = 1234;
        m.cpu.set_q(0, u128::MAX);
        assert_eq!(m.run(128).unwrap().exit_code, 51);
        assert_eq!(m.cpu.x[9], 1234);
        assert_eq!(m.cpu.get_q(0), u128::MAX);
        assert_eq!(m.cpu.sp, STACK);
        assert!(!m.memory.is_mapped(m.memory.read_u64(FLAG).unwrap(), 16));
    }

    #[test]
    fn stub_callbacks_nest_through_an_actual_guest_stack_frame() {
        let mut stubs = StubRegistry::with_builtins();
        stubs.register(
            "outer",
            stub_handler(|_, _, _| {
                StubOutcome::GuestCallback(GuestCallback::new(
                    NEST,
                    [FLAG, 0, 0, 0, 0, 0, 0, 0],
                    |ret, _| GuestCallbackResult::Return(ret.x[0] + 1),
                ))
            }),
        );
        stubs.register(
            "inner",
            stub_handler(|_, _, _| {
                StubOutcome::GuestCallback(GuestCallback::new(
                    ECHO,
                    [7, 0, 0, 0, 0, 0, 0, 0],
                    |ret, _| GuestCallbackResult::Return(ret.x[0] + 1),
                ))
            }),
        );
        let mut m = machine(stubs);
        m.cpu.x[19] = 0xface;
        assert_eq!(m.run(128).unwrap().exit_code, 9);
        assert_eq!(m.memory.read_u64(FLAG).unwrap(), 8);
        assert_eq!(m.cpu.x[19], 0xface);
        assert_eq!(m.cpu.sp, STACK);
        assert_eq!(m.cpu.x[30], EXIT_SENTINEL);
    }

    #[test]
    fn stub_callbacks_park_on_a_semaphore_and_resume_on_the_correct_guest_thread() {
        let mut stubs = StubRegistry::with_builtins();
        stubs.register(
            "outer",
            stub_handler(|a, _, _| {
                StubOutcome::GuestCallback(GuestCallback::new(WAIT_GUEST, a.args, |ret, mem| {
                    assert_eq!(ret.x[0], 0);
                    assert_eq!(mem.read_u64(FLAG).unwrap(), 7);
                    GuestCallbackResult::Return(19)
                }))
            }),
        );
        stubs.register(
            "inner",
            stub_handler(|a, _, _| {
                StubOutcome::GuestCallback(GuestCallback::new(SIGNAL_GUEST, a.args, |ret, mem| {
                    assert_eq!(ret.x[0], 0);
                    mem.write_u64(FLAG, 7).unwrap();
                    GuestCallbackResult::Return(0)
                }))
            }),
        );
        let mut m = machine(stubs);
        m.pthread_call(
            "semaphore_create",
            [u64::from(MACH_TASK_SELF_PORT), PORT_SLOT, 0, 0, 0, 0, 0, 0],
            PC,
        )
        .unwrap();
        let port = u64::from(m.memory.read_u32(PORT_SLOT).unwrap());
        m.pthread_call("pthread_create", [HANDLE, 0, WORKER, port, 0, 0, 0, 0], PC)
            .unwrap();
        m.cpu.pc = OUTER;
        m.cpu.x[0] = port;
        assert_eq!(m.run(128).unwrap().exit_code, 19);
        assert!(!m.threads.main_waiting());
    }

    fn owned_callback(target: u64, arg: u64) -> Machine {
        let mut stubs = StubRegistry::with_builtins();
        stubs.register("outer", stub_handler(move |_, mem, _| {
            let scratch = mem.allocate_scratch(32).unwrap();
            mem.write_u64(FLAG, scratch).unwrap();
            StubOutcome::GuestCallback(
                GuestCallback::new(target, [arg, 0, 0, 0, 0, 0, 0, 0], |_, _| {
                    panic!("shutdown of a guest callback should not resume its success continuation")
                }).with_scratch(scratch)
            )
        }));
        machine(stubs)
    }

    #[test]
    fn stub_callbacks_unwind_memory_faults_and_global_budget_exhaustion() {
        let mut faulting = owned_callback(FAULT, 0x4000);
        assert!(matches!(
            faulting.run(128),
            Err(ExecError::GuestMemoryFault { pc: FAULT, .. })
        ));
        assert_eq!(faulting.cpu.sp, STACK);
        assert!(!faulting
            .memory
            .is_mapped(faulting.memory.read_u64(FLAG).unwrap(), 32));
        let mut runaway = owned_callback(LOOP, 0);
        assert!(matches!(runaway.run(24), Err(ExecError::StepLimit { .. })));
        assert_eq!(runaway.cpu.sp, STACK);
        assert!(!runaway
            .memory
            .is_mapped(runaway.memory.read_u64(FLAG).unwrap(), 32));
    }

    fn forever() -> GuestCallback {
        GuestCallback::new(ECHO, [0; 8], |_, _| GuestCallbackResult::Call(forever()))
    }

    #[test]
    fn stub_callbacks_bound_native_chains_recursion_and_actual_guest_steps() {
        let mut chain = StubRegistry::with_builtins();
        chain.register(
            "outer",
            stub_handler(|_, _, _| StubOutcome::GuestCallback(forever())),
        );
        assert!(matches!(
            machine(chain).run(1_100_000),
            Err(ExecError::GuestCallback {
                reason: "callback chain limit reached",
                ..
            })
        ));

        let mut recursive = StubRegistry::with_builtins();
        recursive.register(
            "outer",
            stub_handler(|_, _, _| {
                StubOutcome::GuestCallback(GuestCallback::new(OUTER, [0; 8], |_, _| {
                    GuestCallbackResult::Return(0)
                }))
            }),
        );
        assert!(matches!(
            machine(recursive).run(1_100_000),
            Err(ExecError::GuestCallback {
                reason: "callback depth limit reached",
                ..
            })
        ));

        let mut runaway = owned_callback(LOOP, 0);
        assert!(matches!(
            runaway.run(1_100_000),
            Err(ExecError::GuestCallback {
                reason: "callback step limit reached",
                ..
            })
        ));
        assert!(!runaway
            .memory
            .is_mapped(runaway.memory.read_u64(FLAG).unwrap(), 32));
    }
}
