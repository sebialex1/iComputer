//! Guest-local Mach counting semaphores. The existing cooperative scheduler
//! owns all waiters; no semaphore operation enters the host kernel.

use super::{Machine, Wait};
use crate::stubs::MACH_TASK_SELF_PORT;
use std::collections::BTreeMap;

const KERN_SUCCESS: u64 = 0;
const KERN_INVALID_ADDRESS: u64 = 1;
const KERN_INVALID_ARGUMENT: u64 = 4;
const KERN_RESOURCE_SHORTAGE: u64 = 6;
const KERN_INVALID_NAME: u64 = 15;
const KERN_INVALID_CAPABILITY: u64 = 20;
const KERN_TERMINATED: u64 = 37;
const SYNC_POLICY_FIFO: u32 = 0;
const SYNC_POLICY_LIFO: u32 = 2;
const FIRST_SEMAPHORE_NAME: u32 = 0x1000;
const MAX_SEMAPHORES: usize = 4096;

struct Semaphore {
    value: i32,
    lifo: bool,
}

pub(super) struct Semaphores {
    next_name: u32,
    by_name: BTreeMap<u32, Semaphore>,
}

impl Default for Semaphores {
    fn default() -> Self {
        Self {
            next_name: FIRST_SEMAPHORE_NAME,
            by_name: BTreeMap::new(),
        }
    }
}

impl Machine {
    pub(super) fn mach_semaphore_call(&mut self, op: &str, a: u64, b: u64, c: u64, d: u64) -> u64 {
        // mach_port_t and the policy/count arguments are all 32-bit on Darwin.
        let name = a as u32;
        match op {
            "semaphore_create" => self.mach_semaphore_create(name, b, c as u32, d as i32),
            "semaphore_destroy" => self.mach_semaphore_destroy(name, b as u32),
            "semaphore_signal" | "semaphore_wait" => {
                if name == MACH_TASK_SELF_PORT {
                    return KERN_INVALID_CAPABILITY;
                }
                let Some(semaphore) = self.threads.semaphores.by_name.get_mut(&name) else {
                    return KERN_INVALID_NAME;
                };
                if op == "semaphore_wait" {
                    if semaphore.value != 0 {
                        semaphore.value -= 1;
                    } else {
                        self.threads.park(Wait::Semaphore(name));
                    }
                } else {
                    let is_waiting = |&(_, wait): &(u64, Wait)| matches!(wait, Wait::Semaphore(port) if port == name);
                    let queue = &mut self.threads.blocked;
                    let index = if semaphore.lifo {
                        queue.iter().rposition(is_waiting)
                    } else {
                        queue.iter().position(is_waiting)
                    };
                    if let Some(index) = index {
                        // Hand this signal directly to one waiter. It must not
                        // also become an available permit for another thread.
                        let (id, _) = queue.remove(index).unwrap();
                        self.threads.resume(id, Some(KERN_SUCCESS));
                    } else if let Some(value) = semaphore.value.checked_add(1) {
                        semaphore.value = value;
                    } else {
                        // Keep the emulator count nonnegative rather than
                        // wrapping the signed Mach count into a waiter state.
                        return KERN_RESOURCE_SHORTAGE;
                    }
                }
                KERN_SUCCESS
            }
            _ => KERN_INVALID_ARGUMENT,
        }
    }

    fn mach_semaphore_create(&mut self, task: u32, out: u64, policy: u32, value: i32) -> u64 {
        if task != MACH_TASK_SELF_PORT
            || value < 0
            || !matches!(policy, SYNC_POLICY_FIFO | SYNC_POLICY_LIFO)
        {
            return KERN_INVALID_ARGUMENT;
        }
        let semaphores = &mut self.threads.semaphores;
        let name = semaphores.next_name;
        // Never reuse a stale guest name or issue MACH_PORT_DEAD.
        if name == u32::MAX || semaphores.by_name.len() >= MAX_SEMAPHORES {
            return KERN_RESOURCE_SHORTAGE;
        }
        if out == 0 || self.memory.write_u32(out, name).is_err() {
            return KERN_INVALID_ADDRESS;
        }
        semaphores.next_name += 1;
        semaphores.by_name.insert(
            name,
            Semaphore {
                value,
                lifo: policy == SYNC_POLICY_LIFO,
            },
        );
        KERN_SUCCESS
    }

    fn mach_semaphore_destroy(&mut self, task: u32, name: u32) -> u64 {
        if task != MACH_TASK_SELF_PORT || self.threads.semaphores.by_name.remove(&name).is_none() {
            return KERN_INVALID_ARGUMENT;
        }
        while let Some(index) = self
            .threads
            .blocked
            .iter()
            .position(|&(_, wait)| matches!(wait, Wait::Semaphore(port) if port == name))
        {
            let (id, _) = self.threads.blocked.remove(index).unwrap();
            self.threads.resume(id, Some(KERN_TERMINATED));
        }
        KERN_SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use crate::{CpuState, ExecError, GuestMemory, Machine, ResolvedImport, StubRegistry};

    const PC: u64 = 0x1000;
    const OUT: u64 = 0x1050;
    const WAIT_WORKER: u64 = 0x1100;
    const SIGNAL_WORKER: u64 = 0x1200;
    const MAIN_WAIT: u64 = 0x1300;
    const CREATE: u64 = 0x1800;
    const DESTROY: u64 = 0x1810;
    const SIGNAL: u64 = 0x1820;
    const WAIT: u64 = 0x1830;
    const TASK: u64 = 0x103;
    const UNTOUCHED: u32 = 0xdead_beef;

    fn branch(pc: u64, target: u64, link: bool) -> u32 {
        (if link { 0x9400_0000 } else { 0x1400_0000 }) | ((target - pc) / 4) as u32
    }

    fn machine() -> Machine {
        let mut memory = GuestMemory::new();
        memory.map_region(PC, 0x1000);
        // Keep the worker's argument and return address across _semaphore_wait.
        let code = [
            0xaa00_03f3, // mov x19, x0
            0xaa1e_03f4, // mov x20, x30
            0xb940_0260, // ldr w0, [x19]
            branch(WAIT_WORKER + 12, WAIT, true),
            0xb900_0660, // str w0, [x19, #4]
            0xaa14_03fe, // mov x30, x20
            0xd65f_03c0, // ret
        ];
        for (i, &word) in code.iter().enumerate() {
            memory
                .write_u32(WAIT_WORKER + (i as u64) * 4, word)
                .unwrap();
        }
        // A startup-style worker signals one semaphore, then blocks on a second.
        let startup_code = [
            0xaa00_03f3, // mov x19, x0
            0xaa1e_03f4, // mov x20, x30
            0xb940_0260, // ldr w0, [x19]
            branch(SIGNAL_WORKER + 12, SIGNAL, true),
            0xb940_0660, // ldr w0, [x19, #4]
            branch(SIGNAL_WORKER + 20, WAIT, true),
            0xb900_0a60, // str w0, [x19, #8]
            0xaa14_03fe, // mov x30, x20
            0xd65f_03c0, // ret
        ];
        for (i, &word) in startup_code.iter().enumerate() {
            memory
                .write_u32(SIGNAL_WORKER + (i as u64) * 4, word)
                .unwrap();
        }
        let main_code = [
            0xaa1e_03f4, // mov x20, x30
            branch(MAIN_WAIT + 4, WAIT, true),
            0xb900_0020, // str w0, [x1]
            0xaa14_03fe, // mov x30, x20
            0xd65f_03c0, // ret
        ];
        for (i, &word) in main_code.iter().enumerate() {
            memory.write_u32(MAIN_WAIT + (i as u64) * 4, word).unwrap();
        }
        let stubs = StubRegistry::with_builtins();
        let imports = [
            ("_semaphore_create", CREATE),
            ("_semaphore_destroy", DESTROY),
            ("_semaphore_signal", SIGNAL),
            ("_semaphore_wait", WAIT),
        ]
        .into_iter()
        .map(|(name, stub_addr)| ResolvedImport {
            known: stubs.has_handler(name),
            name: name.into(),
            library: None,
            stub_addr,
        })
        .collect();
        Machine::new(CpuState::new(PC, 0), memory, stubs, imports)
    }

    fn call(m: &mut Machine, addr: u64, args: [u64; 4]) -> u64 {
        m.cpu.pc = addr;
        m.cpu.x[30] = PC;
        m.cpu.x[..4].copy_from_slice(&args);
        m.step().unwrap();
        assert_eq!(m.cpu.pc, PC);
        m.cpu.x[0]
    }

    fn create(m: &mut Machine, policy: u64, count: u64) -> u64 {
        m.memory.write_u64(OUT, 0x1234_5678_ffff_ffff).unwrap();
        assert_eq!(call(m, CREATE, [TASK, OUT, policy, count]), 0);
        assert_eq!(m.memory.read_u32(OUT + 4).unwrap(), 0x1234_5678);
        let port = u64::from(m.memory.read_u32(OUT).unwrap());
        assert!(![0, TASK, u64::from(u32::MAX)].contains(&port));
        port
    }

    fn start_worker(m: &mut Machine, code: u64, arg: u64, slot: u64) {
        m.pthread_call("pthread_create", [slot, 0, code, arg, 0, 0, 0, 0], PC)
            .unwrap();
        assert_eq!(m.cpu.x[0], 0);
    }

    fn start_waiter(m: &mut Machine, port: u64, block: u64) -> u64 {
        m.memory.write_u32(block, port as u32).unwrap();
        m.memory.write_u32(block + 4, UNTOUCHED).unwrap();
        start_worker(m, WAIT_WORKER, block, block + 8);
        m.pump_pthreads().unwrap();
        assert_eq!(m.memory.read_u32(block + 4).unwrap(), UNTOUCHED);
        block + 4
    }

    fn startup_worker_attributes(m: &mut Machine, attr: u64, priority: u32) {
        use crate::stubs::StubOutcome;
        let param = attr + 64;
        m.memory.write_u64(param, u64::from(priority)).unwrap();
        for (op, value) in [
            ("pthread_attr_init", 0),
            ("pthread_attr_setdetachstate", 2),
            ("pthread_attr_setstacksize", 0x24000),
            ("pthread_attr_setschedpolicy", 4),
            ("pthread_attr_setschedparam", param),
        ] {
            assert_eq!(
                m.stubs.dispatch(
                    op,
                    [attr, value, 0, 0, 0, 0, 0, 0],
                    PC,
                    PC,
                    0,
                    &mut m.memory
                ),
                Some(StubOutcome::Return(0)),
                "{op}"
            );
        }
    }

    #[test]
    fn fixed_priority_worker_runs_first_without_starving_normal_threads() {
        let mut m = machine();
        let marker = 0x1400;
        // mov w1,#42; str w1,[x0]; b .  Both workers consume subsequent slices.
        for (i, w) in [0x5280_0541, 0xb900_0001, 0x1400_0000]
            .into_iter()
            .enumerate()
        {
            m.memory.write_u32(marker + (i as u64) * 4, w).unwrap();
        }
        let low = 0x1450;
        let high = 0x1454;
        let attr = 0x1480;
        start_worker(&mut m, marker, low, 0x1080);
        startup_worker_attributes(&mut m, attr, 90);
        m.pthread_call(
            "pthread_create",
            [0x1088, attr, marker, high, 0, 0, 0, 0],
            PC,
        )
        .unwrap();
        assert_eq!(
            m.cpu.x[0], 0,
            "valid Darwin fixed-priority attributes permit creation"
        );
        m.pump_pthreads().unwrap();
        assert_eq!(m.memory.read_u32(high).unwrap(), 42);
        assert_eq!(
            m.memory.read_u32(low).unwrap(),
            0,
            "the newer higher priority worker ran first"
        );
        for _ in 0..4 {
            m.pump_pthreads().unwrap();
        }
        assert_eq!(
            m.memory.read_u32(low).unwrap(),
            42,
            "a runnable high priority worker cannot starve the guest"
        );
    }

    #[test]
    fn stored_signals_are_consumed_and_a_worker_can_wake_the_main_thread() {
        let mut m = machine();
        let port = create(&mut m, 0, 1);
        assert_eq!(call(&mut m, SIGNAL, [port, 0, 0, 0]), 0);
        assert_eq!(call(&mut m, SIGNAL, [port, 0, 0, 0]), 0);
        for _ in 0..3 {
            assert_eq!(call(&mut m, WAIT, [port, 0, 0, 0]), 0);
            assert!(!m.threads.main_waiting());
        }
        let work = create(&mut m, 0, 0);
        let args = 0x1090;
        m.memory.write_u32(args, port as u32).unwrap();
        m.memory.write_u32(args + 4, work as u32).unwrap();
        m.memory.write_u32(args + 8, UNTOUCHED).unwrap();
        m.memory.write_u32(args + 12, UNTOUCHED).unwrap();
        let attr = 0x10c0;
        startup_worker_attributes(&mut m, attr, 90);
        m.pthread_call(
            "pthread_create",
            [0x1080, attr, SIGNAL_WORKER, args, 0, 0, 0, 0],
            PC,
        )
        .unwrap();
        assert_eq!(m.cpu.x[0], 0, "the audio-style worker must actually start");

        assert_eq!(
            m.call_guest_callback(MAIN_WAIT, &[port, args + 12], &[], 128)
                .unwrap(),
            0
        );
        assert_eq!(
            m.memory.read_u32(args + 12).unwrap(),
            0,
            "main continued after startup"
        );
        assert_eq!(
            m.memory.read_u32(args + 8).unwrap(),
            UNTOUCHED,
            "worker remained parked"
        );
        assert_eq!(call(&mut m, SIGNAL, [work, 0, 0, 0]), 0);
        m.pump_pthreads().unwrap();
        assert_eq!(m.memory.read_u32(args + 8).unwrap(), 0);
        call(&mut m, WAIT, [port, 0, 0, 0]);
        assert!(
            m.threads.main_waiting(),
            "a wake must not also store a signal"
        );
    }

    #[test]
    fn signal_wakes_only_one_worker_in_the_selected_wait_order() {
        for policy in [0, 2] {
            let mut m = machine();
            let port = create(&mut m, policy, 0);
            let a = start_waiter(&mut m, port, 0x1060);
            let b = start_waiter(&mut m, port, 0x1070);
            let (first, second) = if policy == 0 { (a, b) } else { (b, a) };
            assert_eq!(call(&mut m, SIGNAL, [port, 0, 0, 0]), 0);
            m.pump_pthreads().unwrap();
            assert_eq!(m.memory.read_u32(first).unwrap(), 0);
            assert_eq!(m.memory.read_u32(second).unwrap(), UNTOUCHED);
            assert_eq!(call(&mut m, SIGNAL, [port, 0, 0, 0]), 0);
            m.pump_pthreads().unwrap();
            assert_eq!(m.memory.read_u32(second).unwrap(), 0);
        }
    }

    #[test]
    fn destroy_wakes_waiters_with_terminated_and_invalidates_the_port() {
        let mut m = machine();
        let port = create(&mut m, 0, 0);
        let a = start_waiter(&mut m, port, 0x1060);
        let b = start_waiter(&mut m, port, 0x1070);
        assert_eq!(call(&mut m, DESTROY, [TASK, port, 0, 0]), 0);
        m.pump_pthreads().unwrap();
        m.pump_pthreads().unwrap();
        assert_eq!(m.memory.read_u32(a).unwrap(), 37);
        assert_eq!(m.memory.read_u32(b).unwrap(), 37);
        assert_eq!(call(&mut m, SIGNAL, [port, 0, 0, 0]), 15);
        assert_eq!(call(&mut m, WAIT, [port, 0, 0, 0]), 15);
        assert_eq!(call(&mut m, DESTROY, [TASK, port, 0, 0]), 4);
        assert_ne!(create(&mut m, 0, 0), port);
    }

    #[test]
    fn invalid_arguments_leave_output_and_live_counts_unchanged() {
        let mut m = machine();
        m.memory.write_u32(OUT, UNTOUCHED).unwrap();
        for args in [
            [0, OUT, 0, 1],
            [TASK, OUT, 1, 0],
            [TASK, OUT, 0, u32::MAX as u64],
        ] {
            assert_eq!(call(&mut m, CREATE, args), 4);
            assert_eq!(m.memory.read_u32(OUT).unwrap(), UNTOUCHED);
        }
        m.memory.write_u32(0x1ffc, UNTOUCHED).unwrap();
        assert_eq!(call(&mut m, CREATE, [TASK, 0x1ffe, 0, 0]), 1);
        assert_eq!(m.memory.read_u32(0x1ffc).unwrap(), UNTOUCHED);
        let port = create(&mut m, 0, 1);
        assert_eq!(call(&mut m, DESTROY, [0, port, 0, 0]), 4);
        assert_eq!(call(&mut m, WAIT, [TASK, 0, 0, 0]), 20);
        assert!(!m.threads.main_waiting());
        assert_eq!(call(&mut m, WAIT, [port, 0, 0, 0]), 0);
        assert!(!m.threads.main_waiting());
        call(&mut m, WAIT, [port, 0, 0, 0]);
        assert!(matches!(m.pump_pthreads(), Err(ExecError::Pthread(_))));
    }
}
