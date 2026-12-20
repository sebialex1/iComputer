//! Monotonic sleep deadlines in the cooperative guest scheduler.
use super::{ExecError, Machine, Threads, Wait};
use std::time::{Duration, Instant};

const EOVERFLOW: u32 = 84;

impl Threads {
    pub(super) fn next_sleep_deadline(&self) -> Option<Instant> {
        self.blocked
            .iter()
            .filter_map(|&(_, wait)| match wait {
                Wait::Sleep(deadline) => Some(deadline),
                _ => None,
            })
            .chain(self.next_wait_deadline())
            .min()
    }

    fn wake_sleepers(&mut self, now: Instant) {
        self.expire_waits(now);
        let mut i = 0;
        while i < self.blocked.len() {
            if matches!(self.blocked[i].1, Wait::Sleep(deadline) if deadline <= now) {
                let (id, _) = self.blocked.remove(i).unwrap();
                self.resume(id, Some(0));
            } else {
                i += 1;
            }
        }
    }
}

impl Machine {
    pub(super) fn pthread_usleep(&mut self, useconds: u32) -> Result<u64, ExecError> {
        if useconds == 0 {
            return Ok(0);
        }
        let interval = Duration::from_micros(u64::from(useconds));
        let Some(deadline) = Instant::now().checked_add(interval) else {
            let errno = self.pthread_errno_address()?;
            self.memory.write_u32(errno, EOVERFLOW)?;
            return Ok(u64::from(u32::MAX)); // C int -1.
        };
        // Its return PC/status is saved in the parked context. The guest has
        // no signal-delivery mechanism yet, so only this deadline wakes it.
        self.threads.park(Wait::Sleep(deadline));
        Ok(0)
    }

    pub(super) fn service_thread_sleepers(&mut self) {
        while let Some(deadline) = self.threads.next_sleep_deadline() {
            let now = Instant::now();
            if deadline <= now {
                self.threads.wake_sleepers(now);
                self.dispatch_fire_timers(now);
                break;
            }
            if !self.threads.main_waiting() || !self.threads.ready.is_empty() {
                break;
            }
            // With both main and all workers parked, wait for the nearest
            // deadline rather than spinning. Never do this in a worker slice.
            std::thread::sleep(deadline.duration_since(now));
        }
        if let Some(status) = self.threads.main_status.take() {
            self.cpu.x[0] = status;
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{CpuState, GuestMemory, Machine, ResolvedImport, StubRegistry};
    use std::time::{Duration, Instant};

    const PC: u64 = 0x1000;
    const WORKER_WRITE: u64 = 0x1100;
    const WORKER_SLEEP: u64 = 0x1200;
    const FLAG: u64 = 0x1400;
    const HANDLE: u64 = 0x1410;
    const RESULT: u64 = 0x1420;
    const USLEEP: u64 = 0x1800;
    const JOIN: u64 = 0x1810;
    const SHORT_US: u64 = 2500;

    fn machine() -> Machine {
        let mut mem = GuestMemory::new();
        mem.map_region(PC, 0x1000);
        mem.write_u32(PC, 0xd65f_03c0).unwrap();
        for (start, words) in [
            (WORKER_WRITE, vec![0x5280_0541, 0xb900_0001, 0xd65f_03c0]),
            (
                WORKER_SLEEP,
                vec![
                    0xaa1e_03f4,                          // mov x20,x30
                    0x5280_0000 | (SHORT_US as u32) << 5, // mov w0,#2500
                    0x9400_0000 | ((USLEEP - WORKER_SLEEP - 8) / 4) as u32,
                    0x5280_00e0, // mov w0,#7
                    0xaa14_03fe, // mov x30,x20
                    0xd65f_03c0, // ret
                ],
            ),
        ] {
            for (i, word) in words.into_iter().enumerate() {
                mem.write_u32(start + 4 * (i as u64), word).unwrap();
            }
        }
        let stubs = StubRegistry::with_builtins();
        let imports = [("_usleep", USLEEP), ("_pthread_join", JOIN)]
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
    fn usleep_parks_main_and_runs_ready_sibling_before_the_deadline() {
        let mut m = machine();
        spawn(&mut m, WORKER_WRITE, FLAG);
        m.cpu.pc = USLEEP;
        m.cpu.x[30] = PC;
        m.cpu.x[0] = 5_000_000; // Darwin accepts intervals greater than one second.
        m.step().unwrap();
        assert!(m.threads.main_waiting());
        assert_eq!(m.memory.read_u32(FLAG).unwrap(), 0);
        m.pump_pthreads().unwrap();
        assert_eq!(m.memory.read_u32(FLAG).unwrap(), 42);
        assert!(
            m.threads.main_waiting(),
            "runnable work did not wait for the deadline"
        );
    }

    #[test]
    fn usleep_wakes_a_worker_when_main_is_joining_it_and_no_other_thread_is_ready() {
        let mut m = machine();
        let worker = spawn(&mut m, WORKER_SLEEP, 0);
        let before = Instant::now();
        assert_eq!(
            m.call_guest_callback(JOIN, &[worker, RESULT], &[], 128)
                .unwrap(),
            0
        );
        assert!(before.elapsed() >= Duration::from_micros(SHORT_US));
        assert_eq!(m.memory.read_u64(RESULT).unwrap(), 7);
    }

    #[test]
    fn usleep_resumes_an_idle_main_and_preserves_thread_errno() {
        let mut m = machine();
        let errno = m.pthread_errno_address().unwrap();
        m.memory.write_u32(errno, 17).unwrap();
        let before = Instant::now();
        assert_eq!(
            m.call_guest_callback(USLEEP, &[SHORT_US], &[], 16).unwrap(),
            0
        );
        assert!(before.elapsed() >= Duration::from_micros(SHORT_US));
        assert!(!m.threads.main_waiting());
        assert_eq!(m.memory.read_u32(errno).unwrap(), 17);
    }

    #[test]
    fn usleep_zero_uses_only_the_darwin_32bit_argument_and_does_not_park() {
        let mut m = machine();
        m.cpu.pc = USLEEP;
        m.cpu.x[30] = PC;
        m.cpu.x[0] = 1u64 << 32;
        m.step().unwrap();
        assert_eq!(m.cpu.x[0], 0);
        assert_eq!(m.cpu.pc, PC);
        assert!(!m.threads.main_waiting());
    }
}
