//! Extra synchronisation for the cooperative guest scheduler: timed condition
//! waits, read/write locks, pthread_once, os_unfair_lock, thread names and the
//! deadline bookkeeping shared with the GCD emulation in `dispatch.rs`.
use super::{
    ExecError, Lock, Machine, Threads, Wait, EBUSY, EDEADLK, EINVAL, EPERM, ETIMEDOUT, MAIN,
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const DARWIN_ONCE_INIT: u64 = 0x30b1_bcc;
const ONCE_DONE: u64 = 0x6f6e_6365_646f_6e65;
const RWLOCK_SIG_INIT: u64 = 0x2da8_b3b4;
const EAGAIN: u64 = 35;
const ERANGE: u64 = 34;

pub(super) enum Extra {
    Status(u64),
    /// Run `func(x0, x1)` on the calling thread and return to the caller.
    Tail {
        func: u64,
        x0: u64,
        x1: u64,
    },
    Unknown,
}

pub(super) enum CondDeadline {
    Forever,
    At(Instant),
    Elapsed,
}

#[derive(Clone, Copy, Default)]
pub(super) struct RwState {
    readers: u32,
    writer: u64,
}

impl Threads {
    /// Record the value a parked thread will observe in x0 when it resumes,
    /// without making it runnable.
    pub(super) fn set_status(&mut self, id: u64, status: u64) {
        if id == MAIN {
            self.main_status = Some(status);
        } else if let Some(cpu) = self.workers.get_mut(&id).and_then(|w| w.cpu.as_mut()) {
            cpu.x[0] = status;
        }
    }

    pub(super) fn next_wait_deadline(&self) -> Option<Instant> {
        let waits = self.blocked.iter().filter_map(|&(_, wait)| match wait {
            Wait::Condition { deadline, .. }
            | Wait::DispatchSemaphore { deadline, .. }
            | Wait::DispatchGroup { deadline, .. } => deadline,
            _ => None,
        });
        waits.chain(self.dispatch.next_timer()).min()
    }

    /// Time out every timed wait whose deadline has passed.
    pub(super) fn expire_waits(&mut self, now: Instant) {
        let mut i = 0;
        while i < self.blocked.len() {
            let (id, wait) = self.blocked[i];
            match wait {
                Wait::Condition {
                    mutex,
                    deadline: Some(deadline),
                    ..
                } if deadline <= now => {
                    self.blocked.remove(i);
                    self.set_status(id, ETIMEDOUT);
                    // Like POSIX, the timed-out waiter returns holding the mutex.
                    if self.locks[&mutex].owner == 0 {
                        self.acquire_for(mutex, id);
                    } else {
                        self.blocked.push_back((id, Wait::Mutex(mutex)));
                    }
                }
                Wait::DispatchSemaphore {
                    addr,
                    deadline: Some(deadline),
                } if deadline <= now => {
                    self.blocked.remove(i);
                    // The abandoned wait gives its decrement back.
                    if let Some(sem) = self.dispatch.sems.get_mut(&addr) {
                        sem.value += 1;
                    }
                    self.resume(id, Some(dispatch_timeout()));
                }
                Wait::DispatchGroup {
                    deadline: Some(deadline),
                    ..
                } if deadline <= now => {
                    self.blocked.remove(i);
                    self.resume(id, Some(dispatch_timeout()));
                }
                _ => i += 1,
            }
        }
    }

    fn rw_free_for(&self, addr: u64, write: bool) -> bool {
        let state = self.rwlocks.get(&addr).copied().unwrap_or_default();
        if write {
            state.writer == 0 && state.readers == 0
        } else {
            state.writer == 0
        }
    }

    /// Hand a released rwlock to queued waiters in FIFO order. A blocked
    /// writer stops later readers from overtaking it.
    fn rw_grant(&mut self, addr: u64) {
        let mut i = 0;
        while i < self.blocked.len() {
            let (id, wait) = self.blocked[i];
            match wait {
                Wait::RwLock { addr: a, write } if a == addr => {
                    if !self.rw_free_for(addr, write) {
                        break;
                    }
                    self.blocked.remove(i);
                    let state = self.rwlocks.get_mut(&addr).unwrap();
                    if write {
                        state.writer = id;
                    } else {
                        state.readers += 1;
                    }
                    self.resume(id, Some(0));
                    if write {
                        break;
                    }
                }
                _ => i += 1,
            }
        }
    }
}

pub(super) fn dispatch_timeout() -> u64 {
    // dispatch_*_wait report a non-zero long on timeout; Darwin uses
    // KERN_OPERATION_TIMED_OUT (49).
    49
}

impl Machine {
    /// Decode the timespec argument of pthread_cond_timedwait*.
    pub(super) fn cond_deadline(&mut self, op: &str, ts: u64) -> Result<CondDeadline, u64> {
        let (Ok(sec), Ok(nsec)) = (self.memory.read_u64(ts), self.memory.read_u64(ts + 8)) else {
            return Err(EINVAL);
        };
        let (sec, nsec) = (sec as i64, nsec as i64);
        if !(0..1_000_000_000).contains(&nsec) {
            return Err(EINVAL);
        }
        let wait = if op == "pthread_cond_timedwait_relative_np" {
            if sec < 0 {
                Duration::ZERO
            } else {
                Duration::new(sec as u64, nsec as u32)
            }
        } else {
            // Absolute CLOCK_REALTIME deadline.
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default();
            let target = if sec < 0 {
                Duration::ZERO
            } else {
                Duration::new(sec as u64, nsec as u32)
            };
            target.saturating_sub(now)
        };
        if wait.is_zero() {
            return Ok(CondDeadline::Elapsed);
        }
        Ok(match Instant::now().checked_add(wait) {
            Some(deadline) => CondDeadline::At(deadline),
            None => CondDeadline::Forever,
        })
    }

    fn rw_resolve(&mut self, addr: u64) -> bool {
        if addr == 0 || !self.memory.is_mapped(addr, 16) {
            return false;
        }
        if self.threads.rwlocks.contains_key(&addr) {
            return true;
        }
        // Static PTHREAD_RWLOCK_INITIALIZER (and zero-filled storage).
        if matches!(self.memory.read_u64(addr), Ok(0 | RWLOCK_SIG_INIT)) {
            self.threads.rwlocks.insert(addr, RwState::default());
            true
        } else {
            false
        }
    }

    pub(super) fn extra_call(&mut self, op: &str, args: [u64; 8]) -> Result<Extra, ExecError> {
        let [a, b, c, ..] = args;
        let active = self.threads.active;
        let status = match op {
            "pthread_main_np" => u64::from(active == MAIN),
            "pthread_getname_np" => {
                let name = self.threads.names.get(&a).cloned().unwrap_or_else(|| {
                    if a == MAIN {
                        "main".to_string()
                    } else {
                        String::new()
                    }
                });
                if !self.threads.workers.contains_key(&a) && a != MAIN {
                    3 // ESRCH
                } else if b == 0 || c == 0 {
                    EINVAL
                } else if name.len() as u64 >= c {
                    ERANGE
                } else {
                    let mut bytes = name.into_bytes();
                    bytes.push(0);
                    if self.memory.write_bytes(b, &bytes).is_ok() {
                        0
                    } else {
                        EINVAL
                    }
                }
            }
            "pthread_once" => {
                if a == 0 || !self.memory.is_mapped(a, 16) {
                    EINVAL
                } else if self.memory.read_u64(a) == Ok(DARWIN_ONCE_INIT) && b != 0 {
                    // Mark done first: a cooperative re-entrant caller must
                    // not run the initialiser twice.
                    self.memory.write_u64(a, ONCE_DONE)?;
                    return Ok(Extra::Tail {
                        func: b,
                        x0: 0,
                        x1: 0,
                    });
                } else {
                    0
                }
            }
            "os_unfair_lock_lock" | "os_unfair_lock_trylock" | "os_unfair_lock_unlock" => {
                if a == 0 || !self.memory.is_mapped(a, 4) {
                    return Err(ExecError::Pthread("bad os_unfair_lock"));
                }
                let lock = self.threads.locks.entry(a).or_insert_with(Lock::default);
                match op {
                    "os_unfair_lock_unlock" => {
                        if lock.owner == active {
                            let idle = self.threads.unlock(a) == 0
                                && self.threads.locks.get(&a).is_some_and(|l| l.owner == 0);
                            if idle {
                                self.memory.write_u32(a, 0)?;
                            }
                        }
                        0
                    }
                    _ if lock.owner == 0 => {
                        lock.owner = active;
                        lock.depth = 1;
                        self.memory.write_u32(a, active as u32)?;
                        1
                    }
                    "os_unfair_lock_trylock" => 0,
                    _ if lock.owner == active => {
                        return Err(ExecError::Pthread("recursive os_unfair_lock_lock"))
                    }
                    _ => {
                        self.threads.park(Wait::Mutex(a));
                        0
                    }
                }
            }
            "pthread_rwlock_init" => {
                if a == 0 || !self.memory.is_mapped(a, 16) {
                    EINVAL
                } else if self
                    .threads
                    .rwlocks
                    .get(&a)
                    .is_some_and(|s| s.readers != 0 || s.writer != 0)
                    || self.rw_has_waiters(a)
                {
                    EBUSY
                } else {
                    self.threads.rwlocks.insert(a, RwState::default());
                    0
                }
            }
            "pthread_rwlock_destroy" => {
                if !self.rw_resolve(a) {
                    EINVAL
                } else if self.threads.rwlocks[&a].readers != 0
                    || self.threads.rwlocks[&a].writer != 0
                    || self.rw_has_waiters(a)
                {
                    EBUSY
                } else {
                    self.threads.rwlocks.remove(&a);
                    0
                }
            }
            "pthread_rwlock_rdlock"
            | "pthread_rwlock_tryrdlock"
            | "pthread_rwlock_wrlock"
            | "pthread_rwlock_trywrlock" => {
                if !self.rw_resolve(a) {
                    EINVAL
                } else {
                    let write = op.contains("wr");
                    let try_only = op.contains("try");
                    let state = self.threads.rwlocks[&a];
                    if state.writer == active {
                        if try_only {
                            EBUSY
                        } else {
                            EDEADLK
                        }
                    } else if self.threads.rw_free_for(a, write) {
                        let state = self.threads.rwlocks.get_mut(&a).unwrap();
                        if write {
                            state.writer = active;
                        } else {
                            state.readers += 1;
                        }
                        0
                    } else if try_only {
                        EBUSY
                    } else {
                        self.threads.park(Wait::RwLock { addr: a, write });
                        0
                    }
                }
            }
            "pthread_rwlock_unlock" => {
                if !self.rw_resolve(a) {
                    EINVAL
                } else {
                    let state = self.threads.rwlocks.get_mut(&a).unwrap();
                    if state.writer == active {
                        state.writer = 0;
                    } else if state.readers > 0 && state.writer == 0 {
                        state.readers -= 1;
                    } else {
                        return Ok(Extra::Status(EPERM));
                    }
                    self.threads.rw_grant(a);
                    0
                }
            }
            _ => return self.dispatch_extra_call(op, args),
        };
        Ok(Extra::Status(status))
    }

    fn rw_has_waiters(&self, addr: u64) -> bool {
        self.threads
            .blocked
            .iter()
            .any(|&(_, wait)| matches!(wait, Wait::RwLock { addr: a, .. } if a == addr))
    }
}

#[allow(dead_code)]
const _: u64 = EAGAIN;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{cpu::CpuState, memory::GuestMemory, stubs::StubRegistry};

    const CODE: u64 = 0x1000;
    const FN_INC: u64 = 0x1100;
    const BLOCK: u64 = 0x1200;
    const DESC: u64 = 0x1300;
    const DATA: u64 = 0x1400;
    const MUTEX: u64 = 0x1500;
    const COND: u64 = 0x1580;
    const TS: u64 = 0x1600;
    const RW: u64 = 0x1700;
    const ONCE: u64 = 0x1780;
    const OUT: u64 = 0x1800;

    fn machine() -> Machine {
        let mut memory = GuestMemory::new();
        memory.map_region(CODE, 0x1000);
        memory.write_u32(CODE, 0xd65f_03c0).unwrap();
        // void inc(void *block): ++*(u32 *)block->captured
        for (i, word) in [
            0xf940_1001u32,
            0xb940_0022,
            0x1100_0442,
            0xb900_0022,
            0xd65f_03c0,
        ]
        .into_iter()
        .enumerate()
        {
            memory.write_u32(FN_INC + 4 * i as u64, word).unwrap();
        }
        memory.write_u64(BLOCK + 16, FN_INC).unwrap();
        memory.write_u64(BLOCK + 24, DESC).unwrap();
        memory.write_u64(BLOCK + 32, DATA).unwrap();
        memory.write_u64(DESC + 8, 40).unwrap();
        Machine::new(
            CpuState::new(CODE, 0),
            memory,
            StubRegistry::with_builtins(),
            vec![],
        )
    }

    fn call(m: &mut Machine, op: &str, args: &[u64]) -> u64 {
        let mut regs = [0u64; 8];
        regs[..args.len()].copy_from_slice(args);
        m.pthread_call(op, regs, CODE).unwrap();
        m.cpu.x[0]
    }

    fn pump_until(m: &mut Machine, mut done: impl FnMut(&Machine) -> bool) {
        let start = Instant::now();
        while !done(m) {
            m.pump_pthreads().unwrap();
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "scheduler stalled"
            );
        }
    }

    fn counter(m: &Machine) -> u32 {
        m.memory.read_u32(DATA).unwrap()
    }

    #[test]
    fn timed_condition_wait_times_out_holding_the_mutex() {
        let mut m = machine();
        call(&mut m, "pthread_mutex_init", &[MUTEX, 0]);
        call(&mut m, "pthread_cond_init", &[COND, 0]);
        m.memory.write_u64(TS, 0).unwrap();
        m.memory.write_u64(TS + 8, 8_000_000).unwrap(); // 8 ms relative
        assert_eq!(call(&mut m, "pthread_mutex_lock", &[MUTEX]), 0);
        let started = Instant::now();
        call(
            &mut m,
            "pthread_cond_timedwait_relative_np",
            &[COND, MUTEX, TS],
        );
        assert!(m.threads.main_waiting());
        pump_until(&mut m, |m| !m.threads.main_waiting());
        assert_eq!(m.cpu.x[0], ETIMEDOUT);
        assert!(started.elapsed() >= Duration::from_millis(8));
        assert_eq!(m.threads.locks[&MUTEX].owner, MAIN, "mutex re-acquired");
        assert_eq!(call(&mut m, "pthread_mutex_unlock", &[MUTEX]), 0);
    }

    #[test]
    fn signal_before_deadline_returns_zero_and_bad_timespec_is_einval() {
        let mut m = machine();
        call(&mut m, "pthread_mutex_init", &[MUTEX, 0]);
        call(&mut m, "pthread_cond_init", &[COND, 0]);
        m.memory.write_u64(TS, 30).unwrap();
        m.memory.write_u64(TS + 8, 1_000_000_000).unwrap();
        call(&mut m, "pthread_mutex_lock", &[MUTEX]);
        assert_eq!(
            call(
                &mut m,
                "pthread_cond_timedwait_relative_np",
                &[COND, MUTEX, TS]
            ),
            EINVAL
        );
        m.memory.write_u64(TS + 8, 0).unwrap();
        call(&mut m, "pthread_create", &[OUT, 0, CODE]);
        let tid = m.memory.read_u64(OUT).unwrap();
        call(
            &mut m,
            "pthread_cond_timedwait_relative_np",
            &[COND, MUTEX, TS],
        );
        assert!(m.threads.main_waiting());
        m.threads.active = tid;
        call(&mut m, "pthread_mutex_lock", &[MUTEX]);
        call(&mut m, "pthread_cond_signal", &[COND]);
        call(&mut m, "pthread_mutex_unlock", &[MUTEX]);
        m.threads.active = MAIN;
        assert!(!m.threads.main_waiting());
        assert_eq!(m.cpu.x[0], 0, "a real signal is not a timeout");
        assert!(m.threads.next_wait_deadline().is_none(), "deadline cleared");
    }

    #[test]
    fn absolute_deadline_in_the_past_times_out_without_blocking() {
        let mut m = machine();
        call(&mut m, "pthread_mutex_init", &[MUTEX, 0]);
        call(&mut m, "pthread_cond_init", &[COND, 0]);
        m.memory.write_u64(TS, 1).unwrap(); // 1970
        m.memory.write_u64(TS + 8, 0).unwrap();
        call(&mut m, "pthread_mutex_lock", &[MUTEX]);
        assert_eq!(
            call(&mut m, "pthread_cond_timedwait", &[COND, MUTEX, TS]),
            ETIMEDOUT
        );
        assert!(!m.threads.main_waiting());
    }

    #[test]
    fn rwlock_allows_readers_excludes_writers_and_grants_on_unlock() {
        let mut m = machine();
        assert_eq!(call(&mut m, "pthread_rwlock_init", &[RW, 0]), 0);
        assert_eq!(call(&mut m, "pthread_rwlock_rdlock", &[RW]), 0);
        assert_eq!(call(&mut m, "pthread_rwlock_tryrdlock", &[RW]), 0);
        assert_eq!(call(&mut m, "pthread_rwlock_trywrlock", &[RW]), EBUSY);
        assert_eq!(call(&mut m, "pthread_rwlock_destroy", &[RW]), EBUSY);
        call(&mut m, "pthread_create", &[OUT, 0, CODE]);
        let tid = m.memory.read_u64(OUT).unwrap();
        m.threads.active = tid;
        call(&mut m, "pthread_rwlock_wrlock", &[RW]);
        assert!(m.threads.waiting(tid));
        m.threads.active = MAIN;
        assert_eq!(call(&mut m, "pthread_rwlock_unlock", &[RW]), 0);
        assert!(m.threads.waiting(tid), "one reader remains");
        assert_eq!(call(&mut m, "pthread_rwlock_unlock", &[RW]), 0);
        assert!(!m.threads.waiting(tid), "writer was granted");
        assert_eq!(m.threads.rwlocks[&RW].writer, tid);
        assert_eq!(
            call(&mut m, "pthread_rwlock_rdlock", &[RW]),
            0,
            "parks behind writer"
        );
        assert!(m.threads.main_waiting());
    }

    #[test]
    fn pthread_once_runs_the_routine_exactly_once() {
        let mut m = machine();
        m.memory.write_u64(ONCE, DARWIN_ONCE_INIT).unwrap();
        m.pthread_call("pthread_once", [ONCE, FN_INC, 0, 0, 0, 0, 0, 0], 0x2000)
            .unwrap();
        assert_eq!((m.cpu.pc, m.cpu.x[30]), (FN_INC, 0x2000));
        m.pthread_call("pthread_once", [ONCE, FN_INC, 0, 0, 0, 0, 0, 0], 0x2000)
            .unwrap();
        assert_eq!((m.cpu.pc, m.cpu.x[0]), (0x2000, 0));
    }

    #[test]
    fn dispatch_group_runs_serial_blocks_then_wait_completes() {
        let mut m = machine();
        let queue = call(&mut m, "dispatch_queue_create", &[0, 0]);
        let group = call(&mut m, "dispatch_group_create", &[]);
        assert!(queue != 0 && group != 0);
        for _ in 0..3 {
            call(&mut m, "dispatch_group_async", &[group, queue, BLOCK]);
        }
        assert_eq!(counter(&m), 0, "blocks run on workers, not inline");
        assert_eq!(
            m.threads.dispatch.queues[&queue].running, 1,
            "serial: one at a time"
        );
        call(&mut m, "dispatch_group_wait", &[group, u64::MAX]);
        assert!(m.threads.main_waiting());
        pump_until(&mut m, |m| !m.threads.main_waiting());
        assert_eq!(counter(&m), 3);
        assert_eq!(m.cpu.x[0], 0);
        // Idle group: wait returns immediately; notify runs at once.
        assert_eq!(call(&mut m, "dispatch_group_wait", &[group, 0]), 0);
        call(&mut m, "dispatch_group_notify", &[group, queue, BLOCK]);
        pump_until(&mut m, |m| counter(m) == 4 && m.threads.workers.is_empty());
    }

    #[test]
    fn dispatch_sync_on_idle_queue_runs_inline_and_busy_queue_blocks_caller() {
        let mut m = machine();
        let queue = call(&mut m, "dispatch_queue_create", &[0, 0]);
        m.pthread_call("dispatch_sync", [queue, BLOCK, 0, 0, 0, 0, 0, 0], 0x2000)
            .unwrap();
        assert_eq!((m.cpu.pc, m.cpu.x[0]), (FN_INC, BLOCK), "inline tail call");
        call(&mut m, "dispatch_async", &[queue, BLOCK]);
        call(&mut m, "dispatch_sync", &[queue, BLOCK]);
        assert!(m.threads.main_waiting());
        pump_until(&mut m, |m| !m.threads.main_waiting());
        assert_eq!(
            counter(&m),
            2,
            "async block, then the sync block, ran on workers"
        );
    }

    #[test]
    fn dispatch_after_waits_for_its_deadline() {
        let mut m = machine();
        let queue = call(&mut m, "dispatch_get_global_queue", &[0, 0]);
        let when = wineglass_host::monotonic_nanos() + 12_000_000;
        call(&mut m, "dispatch_after", &[when, queue, BLOCK]);
        m.pump_pthreads().unwrap();
        assert_eq!(counter(&m), 0);
        let forever = call(&mut m, "dispatch_after", &[u64::MAX, queue, BLOCK]);
        assert_eq!(forever, 0);
        assert_eq!(m.threads.dispatch.timers.len(), 1, "FOREVER never fires");
        let start = Instant::now();
        pump_until(&mut m, |m| counter(m) == 1);
        assert!(start.elapsed() >= Duration::from_millis(5));
    }

    #[test]
    fn dispatch_semaphore_signal_wakes_and_timeout_returns_nonzero() {
        let mut m = machine();
        let sem = call(&mut m, "dispatch_semaphore_create", &[0]);
        assert_eq!(
            call(&mut m, "dispatch_semaphore_wait", &[sem, 0]),
            dispatch_timeout()
        );
        assert_eq!(
            m.threads.dispatch.sems[&sem].value, 0,
            "failed try-wait restores count"
        );
        let when = wineglass_host::monotonic_nanos() + 6_000_000;
        call(&mut m, "dispatch_semaphore_wait", &[sem, when]);
        assert!(m.threads.main_waiting());
        pump_until(&mut m, |m| !m.threads.main_waiting());
        assert_eq!(m.cpu.x[0], dispatch_timeout());
        assert_eq!(m.threads.dispatch.sems[&sem].value, 0);
        call(&mut m, "dispatch_semaphore_wait", &[sem, u64::MAX]);
        assert!(m.threads.main_waiting());
        assert_eq!(call(&mut m, "dispatch_semaphore_signal", &[sem]), 1);
        assert!(!m.threads.main_waiting());
        assert_eq!(call(&mut m, "dispatch_semaphore_signal", &[sem]), 0);
    }

    #[test]
    fn os_unfair_lock_blocks_second_thread_until_unlock() {
        let mut m = machine();
        let lock = DATA + 0x100;
        call(&mut m, "os_unfair_lock_lock", &[lock]);
        assert_ne!(m.memory.read_u32(lock).unwrap(), 0);
        assert_eq!(call(&mut m, "os_unfair_lock_trylock", &[lock]), 0);
        call(&mut m, "pthread_create", &[OUT, 0, CODE]);
        let tid = m.memory.read_u64(OUT).unwrap();
        m.threads.active = tid;
        call(&mut m, "os_unfair_lock_lock", &[lock]);
        assert!(m.threads.waiting(tid));
        m.threads.active = MAIN;
        call(&mut m, "os_unfair_lock_unlock", &[lock]);
        assert!(!m.threads.waiting(tid));
    }
}
