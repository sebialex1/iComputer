//! Cooperative wait continuations for non-main guest workers only.
//! No host sleeps, blocking I/O, or spin-to-deadline inside this path.
use super::{ExecError, Machine, Wait, MAIN};
use crate::stubs::{GuestWait, GuestWaitResult};
use std::time::{Duration, Instant};

const ENOTSUP: u32 = 45;
const EIO: u32 = 5;
pub(super) const CHECK_INTERVAL: Duration = Duration::from_millis(1);
const MAX_WAIT: Duration = Duration::from_secs(30);

pub(super) struct ActiveWait {
    request: GuestWait,
    next_probe: Instant,
    errno: u64,
}

impl Machine {
    pub(in crate::cpu) fn park_guest_stub_wait(
        &mut self,
        request: GuestWait,
        return_pc: u64,
    ) -> Result<(), ExecError> {
        let id = self.threads.current_id();
        let now = Instant::now();
        let errno = self.pthread_errno_address()?;
        self.cpu.pc = return_pc;
        let stack_only = self.threads.workers.get(&id).is_some_and(|worker| {
            self.cpu.sp >= worker.stack
                && self.cpu.sp <= worker.stack_top
                && request.stack_ranges.len() <= 4
                && request.stack_ranges.iter().all(|&(addr, len)| {
                    len > 0
                        && addr >= self.cpu.sp
                        && addr
                            .checked_add(len as u64)
                            .is_some_and(|end| end <= worker.stack_top)
                        && self.memory.is_mapped(addr, len as u64)
                })
        });
        if id == MAIN || !stack_only || request.deadline.saturating_duration_since(now) > MAX_WAIT {
            self.memory.write_u32(errno, ENOTSUP)?;
            self.cpu.x[0] = u64::MAX;
            request.notify_completion(GuestWaitResult::Errno(ENOTSUP));
            return Ok(());
        }
        let next_probe = request.deadline.min(now + CHECK_INTERVAL);
        self.threads.stub_waits.insert(
            id,
            ActiveWait {
                request,
                next_probe,
                errno,
            },
        );
        self.threads.park(Wait::Stub);
        Ok(())
    }

    pub(super) fn service_guest_stub_waiters(&mut self) -> Result<(), ExecError> {
        if self.threads.stub_waits.is_empty() {
            return Ok(());
        }
        let now = Instant::now();
        let all_parked = self.threads.main_waiting() && self.threads.ready.is_empty();
        let mut completed = Vec::new();
        for (&id, waiting) in &mut self.threads.stub_waits {
            let expired = now >= waiting.request.deadline;
            // Do one final nonblocking check before failing an idle join.
            if !all_parked && !expired && now < waiting.next_probe {
                continue;
            }
            match (waiting.request.poll)(&mut self.memory, expired) {
                GuestWaitResult::Pending if !expired => {
                    waiting.next_probe = waiting.request.deadline.min(now + CHECK_INTERVAL);
                }
                GuestWaitResult::Pending => completed.push((id, GuestWaitResult::Errno(EIO))),
                result => completed.push((id, result)),
            }
        }
        for (id, result) in completed {
            self.resume_guest_stub_wait(id, result)?;
        }
        // The current Machine caller must finish synchronously. If main is
        // itself parked and nothing can run, do not block or spin the host
        // to finish these external waits. Return an explicit unsupported
        // error to each worker so its guest join/queue can make progress.
        if self.threads.main_waiting() && self.threads.ready.is_empty() {
            while let Some((&id, _)) = self.threads.stub_waits.first_key_value() {
                self.resume_guest_stub_wait(id, GuestWaitResult::Errno(ENOTSUP))?;
            }
        }
        Ok(())
    }

    fn resume_guest_stub_wait(
        &mut self,
        id: u64,
        result: GuestWaitResult,
    ) -> Result<(), ExecError> {
        let waiting = self
            .threads
            .stub_waits
            .remove(&id)
            .ok_or(ExecError::Pthread("missing guest stub wait"))?;
        let index = self
            .threads
            .blocked
            .iter()
            .position(|&(who, wait)| who == id && matches!(wait, Wait::Stub))
            .ok_or(ExecError::Pthread("missing parked guest stub context"))?;
        self.threads.blocked.remove(index);
        let value = match result {
            GuestWaitResult::Return(value) => value,
            GuestWaitResult::Errno(error) => {
                self.memory.write_u32(waiting.errno, error)?;
                u64::MAX
            }
            GuestWaitResult::Pending => unreachable!(),
        };
        self.threads.resume(id, Some(value));
        waiting.request.notify_completion(result);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        stubs::{stub_handler, GuestWait, GuestWaitResult, StubOutcome},
        CpuState, GuestMemory, Machine, ResolvedImport, StubRegistry,
    };
    use std::time::{Duration, Instant};

    const PC: u64 = 0x1000;
    const WORKER: u64 = 0x1100;
    const SIBLING: u64 = 0x1200;
    const FLAG: u64 = 0x1480;
    const HANDLE: u64 = 0x1490;
    const RESULT: u64 = 0x1498;
    const WAIT: u64 = 0x1800;
    const JOIN: u64 = 0x1810;
    const ERRNO: u64 = 0x1820;

    fn fixture(outside_stack: bool) -> Machine {
        let mut mem = GuestMemory::new();
        mem.map_region(PC, 0x1000);
        let bl = |at, target| 0x9400_0000 | ((target - at) / 4) as u32;
        for (start, words) in [
            (PC, vec![0x5280_0540, 0xd65f_03c0]), // MAIN returns 42
            (
                WORKER,
                vec![
                    0xaa1e_03f3,            // mov x19,x30
                    0xd100_83ff,            // sub sp,sp,#32
                    bl(WORKER + 8, WAIT),   // wait request
                    0xaa00_03f4,            // mov x20,x0
                    bl(WORKER + 16, ERRNO), // get the resumed worker's errno
                    0xb940_0002,            // ldr w2,[x0]
                    0x8b02_0280,            // add x0,x20,x2
                    0x9100_83ff,            // add sp,sp,#32
                    0xaa13_03fe,            // mov x30,x19
                    0xd65f_03c0,            // ret
                ],
            ),
            (SIBLING, vec![0x5280_0541, 0xb900_0001, 0xd65f_03c0]),
        ] {
            for (i, word) in words.into_iter().enumerate() {
                mem.write_u32(start + 4 * i as u64, word).unwrap();
            }
        }
        let mut stubs = StubRegistry::with_builtins();
        stubs.register(
            "fixture_wait",
            stub_handler(move |a, _, _| {
                let buffer = if outside_stack { FLAG } else { a.sp };
                StubOutcome::GuestWait(GuestWait::new(
                    Instant::now() + Duration::from_secs(3),
                    vec![(buffer, 4)],
                    move |mem, expired| {
                        if expired || mem.read_u32(FLAG).unwrap() == 42 {
                            mem.write_u32(buffer, 51).unwrap();
                            GuestWaitResult::Return(if expired { 0 } else { 21 })
                        } else {
                            GuestWaitResult::Pending
                        }
                    },
                ))
            }),
        );
        let imports = [
            ("_fixture_wait", WAIT),
            ("_pthread_join", JOIN),
            ("___error", ERRNO),
        ]
        .into_iter()
        .map(|(name, stub_addr)| ResolvedImport {
            known: stubs.has_handler(name),
            name: name.into(),
            library: None,
            stub_addr,
        })
        .collect();
        Machine::new(CpuState::new(PC, 0), mem, stubs, imports)
    }

    fn spawn(m: &mut Machine, entry: u64, arg: u64) -> u64 {
        m.pthread_call("pthread_create", [HANDLE, 0, entry, arg, 0, 0, 0, 0], PC)
            .unwrap();
        assert_eq!(m.cpu.x[0], 0);
        m.memory.read_u64(HANDLE).unwrap()
    }

    #[test]
    fn guest_wait_lets_main_callback_and_ready_sibling_run() {
        let mut m = fixture(false);
        let worker = spawn(&mut m, WORKER, 0);
        m.pump_pthreads().unwrap();
        assert!(m.threads.waiting(worker));
        assert_eq!(m.call_guest_callback(PC, &[], &[], 32).unwrap(), 42);
        assert!(m.threads.waiting(worker));
        spawn(&mut m, SIBLING, FLAG);
        m.pump_pthreads().unwrap();
        assert_eq!(m.memory.read_u32(FLAG).unwrap(), 42);
        m.threads.stub_waits.get_mut(&worker).unwrap().next_probe = Instant::now();
        m.pump_pthreads().unwrap();
        assert_eq!(
            m.call_guest_callback(JOIN, &[worker, RESULT], &[], 64)
                .unwrap(),
            0
        );
        assert_eq!(m.memory.read_u64(RESULT).unwrap(), 21);
    }

    #[test]
    fn guest_wait_completes_expired_worker_deadline_without_host_sleep() {
        let mut m = fixture(false);
        let worker = spawn(&mut m, WORKER, 0);
        m.pump_pthreads().unwrap();
        assert!(m.threads.waiting(worker));
        m.threads
            .stub_waits
            .get_mut(&worker)
            .unwrap()
            .request
            .deadline = Instant::now();
        m.pump_pthreads().unwrap();
        assert_eq!(
            m.call_guest_callback(JOIN, &[worker, RESULT], &[], 64)
                .unwrap(),
            0
        );
        assert_eq!(m.memory.read_u64(RESULT).unwrap(), 0);
    }

    #[test]
    fn guest_wait_checks_real_ready_work_before_an_idle_join_fails_closed() {
        let mut m = fixture(false);
        let worker = spawn(&mut m, WORKER, 0);
        m.pump_pthreads().unwrap();
        m.threads.stub_waits.get_mut(&worker).unwrap().next_probe =
            Instant::now() + Duration::from_secs(2);
        m.memory.write_u32(FLAG, 42).unwrap();
        assert_eq!(
            m.call_guest_callback(JOIN, &[worker, RESULT], &[], 64)
                .unwrap(),
            0
        );
        assert_eq!(m.memory.read_u64(RESULT).unwrap(), 21);
    }

    #[test]
    fn guest_wait_refuses_main_heap_and_all_parked_without_spinning() {
        let mut m = fixture(false);
        assert_eq!(m.call_guest_callback(WAIT, &[], &[], 32).unwrap(), -1);
        assert!(!m.threads.main_waiting());
        let worker = spawn(&mut m, WORKER, 0);
        m.pump_pthreads().unwrap();
        assert!(m.threads.waiting(worker));
        assert_eq!(
            m.call_guest_callback(JOIN, &[worker, RESULT], &[], 64)
                .unwrap(),
            0
        );
        assert_eq!(m.memory.read_u64(RESULT).unwrap(), 44); // u64(-1) + errno 45
        assert!(m.threads.stub_waits.is_empty());

        let mut m = fixture(true);
        let worker = spawn(&mut m, WORKER, 0);
        m.pump_pthreads().unwrap();
        assert!(!m.threads.waiting(worker));
        assert_eq!(
            m.call_guest_callback(JOIN, &[worker, RESULT], &[], 64)
                .unwrap(),
            0
        );
        assert_eq!(m.memory.read_u64(RESULT).unwrap(), 44);
        assert_eq!(m.memory.read_u32(FLAG).unwrap(), 0);
    }
}
