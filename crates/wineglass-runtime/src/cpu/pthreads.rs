//! Cooperative guest pthreads. CPU contexts and stacks are private; guest memory and
//! imports are shared. Blocking operations park the current context instead of blocking
//! the host/UI thread. This is not a host pthread or real-time scheduling implementation.
mod dispatch;
mod guest_wait;
mod mach_semaphore;
mod sleep;
mod sync_extra;

use super::{CpuState, ExecError, Machine, EXIT_SENTINEL};
use crate::stubs::{os_pthread_getspecific, pthread_attrs, StubOutcome};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use sync_extra::CondDeadline;

const MAIN: u64 = 1;
const EAGAIN: u64 = 35;
const EBUSY: u64 = 16;
const EDEADLK: u64 = 11;
const EINVAL: u64 = 22;
const EPERM: u64 = 1;
const ESRCH: u64 = 3;
const ENOTSUP: u64 = 45;
const ETIMEDOUT: u64 = 60;
const DESTROYED_MUTEX_SIGNATURE: u64 = 0x0000_dead_6d75_7478;
const MAX_THREADS: usize = 64;
const MAX_TLS_KEYS: u64 = 128;
const TLS_DESTRUCTOR_PASSES: u8 = 4;
const SLICE: usize = 2048;
const PRIORITY_BURST: u8 = 3;
const DEFAULT_GUEST_PRIORITY: u16 = 31;

#[derive(Clone, Copy, Default)]
struct Lock {
    kind: u32,
    owner: u64,
    depth: u32,
}

#[derive(Clone, Copy)]
enum Wait {
    Mutex(u64),
    Semaphore(u32),
    Sleep(std::time::Instant),
    Stub,
    Condition {
        condition: u64,
        mutex: u64,
        deadline: Option<std::time::Instant>,
    },
    DispatchSemaphore {
        addr: u64,
        deadline: Option<std::time::Instant>,
    },
    DispatchGroup {
        addr: u64,
        deadline: Option<std::time::Instant>,
    },
    /// Parked in dispatch_sync until the queued job finishes.
    DispatchSync,
    RwLock {
        addr: u64,
        write: bool,
    },
    Join {
        thread: u64,
        completion: JoinCompletion,
    },
}

#[derive(Clone, Copy)]
enum JoinCompletion {
    PthreadResult(u64),
    ClearLibcppHandle(u64),
}

#[derive(Clone, Copy)]
enum TlsDestructor {
    None,
    Guest(u64),
    Libcpp,
}

// Darwin bsdthread_create uses the low 16 bits of the requested priority
// and sets fixed rather than time-sharing scheduling for FIFO/RR. Model
// this as a guest scheduling preference, not host realtime/preemption.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Schedule {
    priority: u16,
    fixed: bool,
}

impl Schedule {
    fn from_attrs(attrs: pthread_attrs::PthreadAttrs) -> Self {
        match attrs.priority {
            Some(priority) => Self {
                priority: priority as u16,
                fixed: attrs.policy != pthread_attrs::SCHED_OTHER,
            },
            None => Self {
                priority: DEFAULT_GUEST_PRIORITY,
                fixed: false,
            },
        }
    }
}

struct Worker {
    cpu: Option<CpuState>,
    entry: u64,
    schedule: Schedule,
    stack: u64,
    stack_top: u64,
    detached: bool,
    result: Option<u64>,
    exiting: Option<u64>,
    tls_pass: u8,
    tls_seen: BTreeSet<u64>,
    job: Option<dispatch::Job>,
}

mod wait_queue {
    use super::{VecDeque, Wait, MAIN};
    use std::ops::Deref;

    #[derive(Default)]
    pub(super) struct WaitQueue {
        entries: VecDeque<(u64, Wait)>,
        // Consulted at guest instruction cadence; update only on mutation.
        pub(super) main_blocked: bool,
        pub(super) generation: u64,
    }

    impl Deref for WaitQueue {
        type Target = VecDeque<(u64, Wait)>;

        fn deref(&self) -> &Self::Target {
            &self.entries
        }
    }

    impl WaitQueue {
        pub(super) fn push_back(&mut self, entry: (u64, Wait)) {
            if entry.0 == MAIN {
                debug_assert!(!self.main_blocked);
                self.main_blocked = true;
            }
            self.entries.push_back(entry);
            self.generation = self.generation.wrapping_add(1);
        }

        pub(super) fn remove(&mut self, index: usize) -> Option<(u64, Wait)> {
            let entry = self.entries.remove(index)?;
            self.generation = self.generation.wrapping_add(1);
            if entry.0 == MAIN {
                self.main_blocked = false;
            }
            Some(entry)
        }

        pub(super) fn discard_thread(&mut self, id: u64) {
            self.entries.retain(|&(thread, _)| thread != id);
            self.generation = self.generation.wrapping_add(1);
            if id == MAIN {
                self.main_blocked = false;
            }
        }
    }
}

pub(super) struct Threads {
    active: u64,
    next_id: u64,
    workers: BTreeMap<u64, Worker>,
    ready: VecDeque<u64>,
    stub_waits: BTreeMap<u64, guest_wait::ActiveWait>,
    priority_burst: u8,
    blocked: wait_queue::WaitQueue,
    semaphores: mach_semaphore::Semaphores,
    locks: BTreeMap<u64, Lock>,
    destroyed_locks: BTreeSet<u64>,
    conditions: BTreeSet<u64>,
    names: BTreeMap<u64, String>,
    errno_slots: BTreeMap<u64, u64>,
    keys: BTreeMap<u64, TlsDestructor>,
    values: BTreeMap<(u64, u64), u64>,
    libcpp_key: Option<u64>,
    main_status: Option<u64>,
    dispatch: dispatch::Dispatch,
    rwlocks: BTreeMap<u64, sync_extra::RwState>,
}

impl Default for Threads {
    fn default() -> Self {
        Self {
            active: MAIN,
            next_id: MAIN + 1,
            workers: BTreeMap::new(),
            ready: VecDeque::new(),
            stub_waits: BTreeMap::new(),
            priority_burst: 0,
            blocked: wait_queue::WaitQueue::default(),
            semaphores: mach_semaphore::Semaphores::default(),
            locks: BTreeMap::new(),
            destroyed_locks: BTreeSet::new(),
            conditions: BTreeSet::new(),
            names: BTreeMap::new(),
            errno_slots: BTreeMap::new(),
            keys: BTreeMap::new(),
            values: BTreeMap::new(),
            libcpp_key: None,
            main_status: None,
            dispatch: dispatch::Dispatch::default(),
            rwlocks: BTreeMap::new(),
        }
    }
}

impl Threads {
    fn next_ready(&mut self) -> Option<u64> {
        if self.ready.len() <= 1 || self.priority_burst >= PRIORITY_BURST {
            self.priority_burst = 0;
            return self.ready.pop_front();
        }
        let mut best = 0;
        for i in 1..self.ready.len() {
            if self.workers[&self.ready[i]].schedule > self.workers[&self.ready[best]].schedule {
                best = i;
            }
        }
        // Keep equal priorities FIFO. Force the oldest runnable thread
        // through periodically if a newer high-priority thread keeps winning.
        if best == 0 {
            self.priority_burst = 0;
            self.ready.pop_front()
        } else {
            self.priority_burst += 1;
            self.ready.remove(best)
        }
    }

    fn available_key(&self) -> Option<u64> {
        // Keys are opaque to the guest, and Darwin reserves TSD slots 0..=9 for
        // libsyscall (slot 1 is __TSD_ERRNO), so hand out from the first slot above
        // that range rather than from 1. See stubs::os_pthread_getspecific.
        let first = u64::from(os_pthread_getspecific::PTHREAD_TSD_START);
        (first..=MAX_TLS_KEYS).find(|key| !self.keys.contains_key(key))
    }

    pub(super) fn main_waiting(&self) -> bool {
        self.blocked.main_blocked
    }

    pub(super) fn on_main_thread(&self) -> bool {
        self.active == MAIN
    }

    pub(super) fn current_id(&self) -> u64 {
        self.active
    }

    pub(super) fn discard_callback_wait(&mut self) {
        self.blocked.discard_thread(self.active);
        self.stub_waits.remove(&self.active);
        if self.active == MAIN {
            self.main_status = None;
        }
    }

    fn waiting(&self, id: u64) -> bool {
        if id == MAIN {
            self.main_waiting()
        } else {
            self.blocked.iter().any(|&(thread, _)| thread == id)
        }
    }

    fn park(&mut self, wait: Wait) {
        debug_assert!(!self.waiting(self.active));
        self.blocked.push_back((self.active, wait));
    }

    fn resume(&mut self, id: u64, status: Option<u64>) {
        if id == MAIN {
            // A None resume must not discard a status (e.g. ETIMEDOUT) that
            // was recorded while the thread was still queued for a mutex.
            if status.is_some() {
                self.main_status = status;
            }
        } else if let Some(worker) = self.workers.get_mut(&id) {
            if let (Some(cpu), Some(status)) = (&mut worker.cpu, status) {
                cpu.x[0] = status;
            }
            self.ready.push_back(id);
        }
    }

    fn acquire_for(&mut self, mutex: u64, id: u64) {
        let lock = self
            .locks
            .get_mut(&mutex)
            .expect("an enqueued mutex cannot be destroyed");
        debug_assert_eq!(lock.owner, 0);
        lock.owner = id;
        lock.depth = 1;
        self.resume(id, None);
    }

    fn grant_next(&mut self, mutex: u64) {
        if let Some(index) = self
            .blocked
            .iter()
            .position(|&(_, wait)| matches!(wait, Wait::Mutex(addr) if addr == mutex))
        {
            let (id, _) = self.blocked.remove(index).unwrap();
            self.acquire_for(mutex, id);
        }
    }

    fn unlock(&mut self, mutex: u64) -> u64 {
        let Some(lock) = self.locks.get_mut(&mutex) else {
            return EINVAL;
        };
        if lock.owner != self.active {
            return EPERM;
        }
        lock.depth -= 1;
        if lock.depth == 0 {
            lock.owner = 0;
            self.grant_next(mutex);
        }
        0
    }

    fn signal(&mut self, condition: u64, broadcast: bool) {
        while let Some(index) = self.blocked.iter().position(|&(_, wait)| {
            matches!(wait, Wait::Condition { condition: address, .. } if address == condition)
        }) {
            let (id, Wait::Condition { mutex, .. }) = self.blocked.remove(index).unwrap() else {
                unreachable!()
            };
            if self.locks[&mutex].owner == 0 {
                self.acquire_for(mutex, id);
            } else {
                self.blocked.push_back((id, Wait::Mutex(mutex)));
            }
            if !broadcast {
                break;
            }
        }
    }

    fn joiner(&self, id: u64) -> Option<usize> {
        self.blocked
            .iter()
            .position(|&(_, wait)| matches!(wait, Wait::Join { thread, .. } if thread == id))
    }

    fn has_mutex_waiter(&self, addr: u64) -> bool {
        self.blocked.iter().any(|&(_, wait)| {
            matches!(wait, Wait::Mutex(mutex) | Wait::Condition { mutex, .. } if mutex == addr)
        })
    }

    fn has_condition_waiter(&self, addr: u64) -> bool {
        self.blocked.iter().any(
            |&(_, wait)| matches!(wait, Wait::Condition { condition, .. } if condition == addr),
        )
    }
}

impl Machine {
    pub(super) fn pthread_call(
        &mut self,
        op: &str,
        args: [u64; 8],
        return_pc: u64,
    ) -> Result<(), ExecError> {
        let op = op.trim_start_matches('_');
        let [a, mut b, c, d, ..] = args;
        let cxx = op.starts_with("ZN");
        let op = match op {
            "ZNSt3__15mutex4lockEv" => "pthread_mutex_lock",
            "ZNSt3__15mutex6unlockEv" => "pthread_mutex_unlock",
            "ZNSt3__15mutexD1Ev" => "pthread_mutex_destroy",
            "ZNSt3__118condition_variable10notify_oneEv" => "pthread_cond_signal",
            "ZNSt3__118condition_variable10notify_allEv" => "pthread_cond_broadcast",
            "ZNSt3__118condition_variableD1Ev" => "pthread_cond_destroy",
            "ZNSt3__118condition_variable4waitERNS_11unique_lockINS_5mutexEEE" => {
                if self.memory.read_bytes(
                    b.checked_add(8)
                        .ok_or(ExecError::Pthread("bad unique_lock"))?,
                    1,
                )?[0]
                    != 1
                {
                    return Err(ExecError::Pthread(
                        "condition_variable wait without an owned unique_lock",
                    ));
                }
                b = self.memory.read_u64(b)?;
                "pthread_cond_wait"
            }
            _ => op,
        };
        let active = self.threads.active;
        let mut tail: Option<(u64, u64, u64)> = None;
        let status = match op {
            "semaphore_create" | "semaphore_destroy" | "semaphore_signal" | "semaphore_wait" => {
                self.mach_semaphore_call(op, a, b, c, d)
            }
            "usleep" => self.pthread_usleep(a as u32)?,
            "pthread_create" => self.pthread_create(a, b, c, d),
            "pthread_join" => self.pthread_join(a, JoinCompletion::PthreadResult(b)),
            "ZNSt3__16thread4joinEv" => {
                let handle = if a == 0 {
                    None
                } else {
                    self.memory.read_u64(a).ok()
                };
                let status = match handle {
                    Some(handle) if handle != 0 => {
                        self.pthread_join(handle, JoinCompletion::ClearLibcppHandle(a))
                    }
                    _ => EINVAL,
                };
                if status != 0 {
                    return Err(Self::cxx_join_error(status));
                }
                0
            }
            "pthread_detach" => {
                if self.threads.joiner(a).is_some() {
                    EINVAL
                } else if let Some(worker) = self.threads.workers.get_mut(&a) {
                    if worker.detached {
                        EINVAL
                    } else {
                        worker.detached = true;
                        if worker.result.is_some() {
                            self.threads.workers.remove(&a);
                            self.threads.names.remove(&a);
                        }
                        0
                    }
                } else {
                    ESRCH
                }
            }
            "pthread_key_create" => {
                let destructor = if b == 0 {
                    TlsDestructor::None
                } else {
                    TlsDestructor::Guest(b)
                };
                if a == 0
                    || !self.memory.is_mapped(a, 8)
                    || (b != 0
                        && (b % 4 != 0
                            || (!self.memory.is_mapped(b, 4) && self.stub_for_addr(b).is_none())))
                {
                    EINVAL
                } else if let Some(key) = self.threads.available_key() {
                    self.memory.write_u64(a, key)?;
                    self.threads.keys.insert(key, destructor);
                    0
                } else {
                    EAGAIN
                }
            }
            "pthread_key_delete" => {
                if matches!(
                    self.threads.keys.get(&a),
                    None | Some(TlsDestructor::Libcpp)
                ) {
                    EINVAL
                } else {
                    self.threads.keys.remove(&a);
                    self.threads.values.retain(|&(_, key), _| key != a);
                    0
                }
            }
            "pthread_getspecific" => self.threads.values.get(&(active, a)).copied().unwrap_or(0),
            "pthread_setspecific" => {
                if !self.threads.keys.contains_key(&a) {
                    EINVAL
                } else {
                    if b == 0 {
                        self.threads.values.remove(&(active, a));
                    } else {
                        self.threads.values.insert((active, a), b);
                    }
                    0
                }
            }
            "pthread_self" => active,
            "pthread_equal" => u64::from(a == b),
            "pthread_threadid_np" => {
                let id = if a == 0 { active } else { a };
                if id != MAIN && !self.threads.workers.contains_key(&id) {
                    ESRCH
                } else if b == 0 || self.memory.write_u64(b, id).is_err() {
                    EINVAL
                } else {
                    0
                }
            }
            "pthread_setname_np" => {
                if a == 0 {
                    EINVAL
                } else {
                    match self.memory.read_cstring(a, 64) {
                        Ok(name) if name.len() < 64 => {
                            self.threads.names.insert(active, name);
                            0
                        }
                        Ok(_) => 34, // ERANGE: exceeds Darwin's 63-byte name limit.
                        Err(_) => EINVAL,
                    }
                }
            }
            "pthread_mutex_init" => {
                if a == 0 || !self.memory.is_mapped(a, 64) {
                    EINVAL
                } else if self
                    .threads
                    .locks
                    .get(&a)
                    .is_some_and(|lock| lock.owner != 0)
                    || self.threads.has_mutex_waiter(a)
                {
                    EBUSY
                } else {
                    let kind = if b == 0 {
                        Some(0)
                    } else {
                        self.memory.read_u32(b).ok()
                    };
                    if let Some(kind @ 0..=2) = kind {
                        self.threads.locks.insert(
                            a,
                            Lock {
                                kind,
                                ..Lock::default()
                            },
                        );
                        self.threads.destroyed_locks.remove(&a);
                        0
                    } else {
                        EINVAL
                    }
                }
            }
            "pthread_mutex_destroy" => {
                if !self.pthread_get_lock(a) {
                    EINVAL
                } else if self.threads.locks[&a].owner != 0 || self.threads.has_mutex_waiter(a) {
                    EBUSY
                } else {
                    self.threads.locks.remove(&a);
                    self.threads.destroyed_locks.insert(a);
                    // Poison the signature (as Darwin does) so a later object
                    // constructed at the same address is distinguishable.
                    self.memory.write_u64(a, DESTROYED_MUTEX_SIGNATURE)?;
                    0
                }
            }
            "pthread_mutex_lock" | "pthread_mutex_trylock" => {
                if !self.pthread_get_lock(a) {
                    EINVAL
                } else {
                    let lock = self.threads.locks.get_mut(&a).unwrap();
                    if lock.owner == 0 {
                        lock.owner = active;
                        lock.depth = 1;
                        0
                    } else if lock.owner == active && lock.kind == 2 {
                        if let Some(depth) = lock.depth.checked_add(1) {
                            lock.depth = depth;
                            0
                        } else {
                            EAGAIN
                        }
                    } else if op == "pthread_mutex_trylock" {
                        EBUSY
                    } else if lock.owner == active && lock.kind == 1 {
                        EDEADLK
                    } else {
                        self.threads.park(Wait::Mutex(a));
                        0
                    }
                }
            }
            "pthread_mutex_unlock" => {
                if self.pthread_get_lock(a) {
                    self.threads.unlock(a)
                } else {
                    EINVAL
                }
            }
            "pthread_cond_init" => {
                // Default process-private attributes only.
                if a == 0 || !self.memory.is_mapped(a, 48) {
                    EINVAL
                } else if self.threads.has_condition_waiter(a) {
                    EBUSY
                } else {
                    self.threads.conditions.insert(a);
                    0
                }
            }
            "pthread_cond_destroy" => {
                if self.threads.has_condition_waiter(a) {
                    EBUSY
                } else if self.pthread_get_condition(a) {
                    self.threads.conditions.remove(&a);
                    self.memory.write_u64(a, 0)?;
                    0
                } else {
                    EINVAL
                }
            }
            "pthread_cond_signal" | "pthread_cond_broadcast" => {
                if self.pthread_get_condition(a) {
                    self.threads.signal(a, op == "pthread_cond_broadcast");
                    0
                } else {
                    EINVAL
                }
            }
            "pthread_cond_wait"
            | "pthread_cond_timedwait"
            | "pthread_cond_timedwait_relative_np" => {
                let timed = op != "pthread_cond_wait";
                let deadline = if timed {
                    match self.cond_deadline(op, c) {
                        Ok(deadline) => deadline,
                        Err(status) => {
                            self.cpu.x[0] = status;
                            self.cpu.pc = return_pc;
                            return Ok(());
                        }
                    }
                } else {
                    CondDeadline::Forever
                };
                let deadline = match deadline {
                    CondDeadline::Forever => None,
                    CondDeadline::At(instant) => Some(instant),
                    CondDeadline::Elapsed => {
                        // Already timed out: report it without blocking, as
                        // long as the caller really owns the mutex.
                        let owned =
                            self.pthread_get_lock(b) && self.threads.locks[&b].owner == active;
                        self.cpu.x[0] = if owned { ETIMEDOUT } else { EINVAL };
                        self.cpu.pc = return_pc;
                        return Ok(());
                    }
                };
                if !self.pthread_get_condition(a) || !self.pthread_get_lock(b) {
                    EINVAL
                } else {
                    let lock = self.threads.locks[&b];
                    if lock.owner == active && lock.depth == 1 {
                        self.threads.park(Wait::Condition {
                            condition: a,
                            mutex: b,
                            deadline,
                        });
                        self.threads.unlock(b)
                    } else if lock.owner == 0 && lock.kind == 0 {
                        // POSIX leaves this undefined. Some Darwin clients wait on
                        // a separate unlocked default mutex. Still park and acquire
                        // that mutex before returning, never pretend a signal arrived.
                        self.threads.park(Wait::Condition {
                            condition: a,
                            mutex: b,
                            deadline,
                        });
                        0
                    } else {
                        EPERM
                    }
                }
            }
            _ => match self.extra_call(op, args)? {
                sync_extra::Extra::Status(status) => status,
                sync_extra::Extra::Tail { func, x0, x1 } => {
                    tail = Some((func, x0, x1));
                    0
                }
                sync_extra::Extra::Unknown => {
                    return Err(ExecError::Pthread("unimplemented pthread operation"))
                }
            },
        };
        if let Some((func, x0, x1)) = tail {
            self.cpu.x[0] = x0;
            self.cpu.x[1] = x1;
            self.cpu.x[30] = return_pc;
            self.cpu.pc = func;
            return Ok(());
        }
        if matches!(
            op,
            "pthread_create"
                | "pthread_cond_wait"
                | "pthread_cond_signal"
                | "pthread_cond_broadcast"
        ) {
            use std::sync::atomic::{AtomicU32, Ordering};
            static SEEN: AtomicU32 = AtomicU32::new(0);
            if SEEN.fetch_add(1, Ordering::Relaxed) < 1500 {
                eprintln!(
                    "[wineglass:threadop] {op} thread={active} a={a:#x} b={b:#x} c={c:#x} status={status} parked={}",
                    self.threads.waiting(active)
                );
            }
        }
        if self.stubs.thread_startup_trace_enabled()
            && (op.starts_with("semaphore_") || matches!(op, "pthread_create" | "pthread_detach"))
        {
            let returned = !(op == "semaphore_wait" && self.threads.waiting(active));
            self.stubs
                .trace_thread_startup(op, returned.then_some(status));
        }
        if cxx && status != 0 {
            return Err(ExecError::Pthread(
                "libc++ synchronization operation failed",
            ));
        }
        self.cpu.x[0] = status;
        self.cpu.pc = return_pc;
        Ok(())
    }

    fn pthread_get_condition(&mut self, addr: u64) -> bool {
        if addr == 0 || !self.memory.is_mapped(addr, 48) {
            return false;
        }
        if self.threads.conditions.contains(&addr) {
            return true;
        }
        // Darwin's static PTHREAD_COND_INITIALIZER.
        if self.memory.read_u64(addr) == Ok(0x3cb0_b1bb) {
            self.threads.conditions.insert(addr);
            true
        } else {
            false
        }
    }

    fn pthread_get_lock(&mut self, addr: u64) -> bool {
        if addr == 0 || !self.memory.is_mapped(addr, 64) {
            return false;
        }
        if self.threads.locks.contains_key(&addr) {
            return true;
        }
        // A destroyed address stays invalid only while its poisoned signature
        // is intact. libc++ std::mutex is constexpr-constructed (no init call)
        // and ~mutex calls destroy, so heap reuse must revive the address.
        if self.threads.destroyed_locks.contains(&addr) {
            if self.memory.read_u64(addr) == Ok(DESTROYED_MUTEX_SIGNATURE) {
                return false;
            }
            self.threads.destroyed_locks.remove(&addr);
        }
        // Darwin static normal initializer. Accept the old runtime's zero-filled
        // representation too, but bind it to a real mutex the first time.
        // Error-checking/recursive/first-fit static initialisers carry
        // their own signatures (0x32AAABA1/2/3).
        let kind = match self.memory.read_u64(addr) {
            Ok(0 | 0x32aa_aba7 | 0x32aa_aba3) => 0,
            Ok(0x32aa_aba1) => 1,
            Ok(0x32aa_aba2) => 2,
            _ => return false,
        };
        self.threads.locks.insert(
            addr,
            Lock {
                kind,
                ..Lock::default()
            },
        );
        true
    }

    fn pthread_create(&mut self, out: u64, attr: u64, entry: u64, argument: u64) -> u64 {
        if out == 0
            || !self.memory.is_mapped(out, 8)
            || entry == 0
            || entry % 4 != 0
            || (!self.memory.is_mapped(entry, 4) && self.stub_for_addr(entry).is_none())
        {
            return EINVAL;
        }
        if self.threads.workers.len() >= MAX_THREADS {
            return EAGAIN;
        }
        let attrs = match pthread_attrs::read(&self.memory, attr) {
            Ok(attrs) => attrs,
            Err(status) => return status,
        };
        let Some(next_id) = self.threads.next_id.checked_add(1) else {
            return EAGAIN;
        };
        let Some(stack) = self.memory.allocate_scratch(attrs.stack_size) else {
            return EAGAIN;
        };
        let id = self.threads.next_id;
        if self.memory.write_u64(out, id).is_err() {
            self.memory.release_scratch(stack);
            return EINVAL;
        }
        let stack_top = (stack + attrs.stack_size) & !15;
        let mut cpu = CpuState::new(entry, stack_top);
        cpu.fp_environment = self.cpu.fp_environment;
        cpu.x[0] = argument;
        cpu.x[30] = EXIT_SENTINEL;
        self.threads.next_id = next_id;
        self.threads.workers.insert(
            id,
            Worker {
                cpu: Some(cpu),
                entry,
                schedule: Schedule::from_attrs(attrs),
                stack,
                stack_top,
                detached: attrs.detached,
                result: None,
                exiting: None,
                tls_pass: 0,
                tls_seen: BTreeSet::new(),
                job: None,
            },
        );
        self.threads.ready.push_back(id);
        0
    }

    fn cxx_join_error(status: u64) -> ExecError {
        match status {
            EDEADLK => ExecError::Pthread("std::thread::join deadlock or self-join"),
            ESRCH => ExecError::Pthread("std::thread::join target thread does not exist"),
            ENOTSUP => ExecError::Pthread("std::thread::join cannot join the main thread"),
            _ => ExecError::Pthread("std::thread::join invalid or non-joinable thread"),
        }
    }

    fn complete_join(&mut self, thread: u64, completion: JoinCompletion, value: u64) -> bool {
        match completion {
            JoinCompletion::PthreadResult(address) => {
                address == 0 || self.memory.write_u64(address, value).is_ok()
            }
            JoinCompletion::ClearLibcppHandle(address) => {
                // An invalidated or replaced handle must not be overwritten
                // by a completion belonging to an older thread.
                self.memory.read_u64(address).ok() == Some(thread)
                    && self.memory.write_u64(address, 0).is_ok()
            }
        }
    }

    fn pthread_join(&mut self, thread: u64, completion: JoinCompletion) -> u64 {
        if thread == self.threads.active {
            return EDEADLK;
        }
        if thread == MAIN {
            return ENOTSUP;
        }
        if let JoinCompletion::PthreadResult(result) = completion {
            if result != 0 && !self.memory.is_mapped(result, 8) {
                return EINVAL;
            }
        }
        let Some(worker) = self.threads.workers.get(&thread) else {
            return ESRCH;
        };
        if worker.detached || self.threads.joiner(thread).is_some() {
            return EINVAL;
        }
        if let Some(value) = worker.result {
            if !self.complete_join(thread, completion, value) {
                return EINVAL;
            }
            self.threads.workers.remove(&thread);
            self.threads.names.remove(&thread);
        } else {
            if matches!(completion, JoinCompletion::ClearLibcppHandle(_)) {
                let mut target = thread;
                for _ in 0..=self.threads.workers.len() {
                    if target == self.threads.active {
                        return EDEADLK;
                    }
                    match self.threads.blocked.iter().find(|&(id, _)| *id == target) {
                        Some((_, Wait::Join { thread, .. })) => target = *thread,
                        _ => break,
                    }
                }
            }
            self.threads.park(Wait::Join { thread, completion });
        }
        0
    }

    pub(super) fn pthread_errno_address(&mut self) -> Result<u64, ExecError> {
        let id = self.threads.active;
        if let Some(&address) = self.threads.errno_slots.get(&id) {
            return Ok(address);
        }
        let address = self
            .memory
            .allocate_scratch(4)
            .ok_or(ExecError::Pthread("cannot allocate a guest errno slot"))?;
        self.threads.errno_slots.insert(id, address);
        Ok(address)
    }

    pub(super) fn libcpp_thread_key_address(&mut self) -> Result<u64, ExecError> {
        if let Some(address) = self.threads.libcpp_key {
            return Ok(address);
        }
        let key = self
            .threads
            .available_key()
            .ok_or(ExecError::Pthread("no libc++ TLS key"))?;
        let address = self
            .memory
            .allocate_scratch(8)
            .ok_or(ExecError::Pthread("no libc++ TLS key storage"))?;
        self.memory.write_u64(address, key)?;
        self.threads.keys.insert(key, TlsDestructor::Libcpp);
        self.threads.libcpp_key = Some(address);
        Ok(address)
    }

    fn pthread_next_destructor(&mut self, id: u64) -> Result<bool, ExecError> {
        self.threads
            .workers
            .get_mut(&id)
            .unwrap()
            .exiting
            .get_or_insert(self.cpu.x[0]);
        if self.run_next_macho_tlv_exit(id) {
            return Ok(true);
        }
        let candidate = {
            let worker = self.threads.workers.get_mut(&id).unwrap();
            let entries = &self.threads.values;
            let keys = &self.threads.keys;
            let eligible = |seen: &BTreeSet<u64>| {
                entries
                    .range((id, 0)..=(id, u64::MAX))
                    .find_map(|(&(_, key), &value)| {
                        let destructor = *keys.get(&key)?;
                        (!seen.contains(&key) && !matches!(destructor, TlsDestructor::None))
                            .then_some((key, value, destructor))
                    })
            };
            let mut item = eligible(&worker.tls_seen);
            if item.is_none()
                && !worker.tls_seen.is_empty()
                && worker.tls_pass + 1 < TLS_DESTRUCTOR_PASSES
            {
                worker.tls_seen.clear();
                worker.tls_pass += 1;
                item = eligible(&worker.tls_seen);
            }
            if let Some((key, _, _)) = item {
                worker.tls_seen.insert(key);
            }
            item
        };
        let Some((key, value, destructor)) = candidate else {
            return Ok(false);
        };
        self.threads.values.remove(&(id, key));
        match destructor {
            TlsDestructor::Guest(address) => {
                self.cpu.pc = address;
                self.cpu.x[0] = value;
                self.cpu.x[30] = EXIT_SENTINEL;
            }
            TlsDestructor::Libcpp => {
                let result = self.stubs.dispatch(
                    "__wineglass_cxx_thread_struct_delete",
                    [value, 0, 0, 0, 0, 0, 0, 0],
                    EXIT_SENTINEL,
                    self.cpu.pc,
                    self.cpu.sp,
                    &mut self.memory,
                );
                if result != Some(StubOutcome::Return(0)) {
                    return Err(ExecError::Pthread("libc++ TLS destructor failed"));
                }
            }
            TlsDestructor::None => unreachable!(),
        }
        Ok(true)
    }

    fn pthread_finish_worker(&mut self, id: u64, value: u64) -> Result<(), ExecError> {
        self.threads.stub_waits.remove(&id);
        self.discard_macho_tlv(id);
        self.threads.values.retain(|&(thread, _), _| thread != id);
        if let Some(address) = self.threads.errno_slots.remove(&id) {
            self.memory.release_scratch(address);
        }
        let job = self.threads.workers.get_mut(&id).and_then(|w| w.job.take());
        let worker = self.threads.workers.get_mut(&id).unwrap();
        worker.result = Some(value);
        self.memory.release_scratch(worker.stack);
        if worker.detached {
            self.threads.workers.remove(&id);
            self.threads.names.remove(&id);
        } else if let Some(index) = self.threads.joiner(id) {
            let (joining, Wait::Join { completion, .. }) =
                self.threads.blocked.remove(index).unwrap()
            else {
                unreachable!()
            };
            if !self.complete_join(id, completion, value) {
                if matches!(completion, JoinCompletion::ClearLibcppHandle(_)) {
                    return Err(Self::cxx_join_error(EINVAL));
                }
                self.threads.resume(joining, Some(EINVAL));
            } else {
                self.threads.workers.remove(&id);
                self.threads.names.remove(&id);
                self.threads.resume(joining, Some(0));
            }
        }
        if let Some(job) = job {
            self.dispatch_job_done(job);
        }
        Ok(())
    }

    fn abandon_faulted_worker(&mut self, mut id: u64) {
        // A fault has no successful exit value. No guest destructors run
        // on the bad context, and non-robust mutex ownership isn't faked.
        while let Some(mut worker) = self.threads.workers.remove(&id) {
            if let Some(job) = worker.job.take() {
                self.dispatch_job_done(job);
            }
            self.threads.ready.retain(|&other| other != id);
            self.threads.blocked.discard_thread(id);
            self.threads.stub_waits.remove(&id);
            self.threads.names.remove(&id);
            self.threads.values.retain(|&(thread, _), _| thread != id);
            if let Some(address) = self.threads.errno_slots.remove(&id) {
                self.memory.release_scratch(address);
            }
            self.discard_worker_guest_callbacks(id);
            self.discard_macho_tlv(id);
            self.memory.release_scratch(worker.stack);
            let Some(index) = self.threads.joiner(id) else {
                break;
            };
            let (joining, Wait::Join { completion, .. }) =
                self.threads.blocked.remove(index).unwrap()
            else {
                unreachable!()
            };
            match completion {
                JoinCompletion::PthreadResult(_) => {
                    self.threads.resume(joining, Some(ESRCH));
                    break;
                }
                JoinCompletion::ClearLibcppHandle(_) if joining == MAIN => {
                    // The original fault escapes the host callback. Do not
                    // leave the next callback parked on the abandoned call.
                    self.threads.main_status = None;
                    break;
                }
                JoinCompletion::ClearLibcppHandle(_) => {
                    // There is no guest C++ exception unwinder. Abort the
                    // dependent worker rather than continuing a void join as
                    // if it had succeeded. Join chains are bounded by workers.
                    id = joining;
                }
            }
        }
    }

    pub(super) fn pump_pthreads(&mut self) -> Result<(), ExecError> {
        if self.threads.active != MAIN {
            return Err(ExecError::Pthread("recursive scheduling is unsupported"));
        }
        self.service_guest_stub_waiters()?;
        self.service_thread_sleepers();
        if let Some(id) = self.threads.next_ready() {
            let mut main = self
                .threads
                .workers
                .get_mut(&id)
                .and_then(|worker| worker.cpu.take())
                .ok_or(ExecError::Pthread("runnable thread has no CPU context"))?;
            std::mem::swap(&mut self.cpu, &mut main);
            self.memory.reservation = None;
            self.threads.active = id;
            let mut finished = None;
            let mut result = Ok(());
            // A running worker is queried before every instruction to catch
            // a stub that just blocked it. The answer cannot change without a
            // wait-queue mutation; unrelated parked threads are common.
            let mut observed = self.threads.blocked.generation.wrapping_sub(1);
            for _ in 0..SLICE {
                let current = self.threads.blocked.generation;
                if observed != current {
                    if self.threads.waiting(id) {
                        break;
                    }
                    observed = current;
                }
                if self.cpu.pc == EXIT_SENTINEL && !self.active_has_guest_callback() {
                    match self.pthread_next_destructor(id) {
                        Ok(true) => continue,
                        Ok(false) => finished = self.threads.workers[&id].exiting,
                        Err(error) => result = Err(error),
                    }
                    break;
                }
                match self.step_with_memory_fault_pc() {
                    Ok(None) => {}
                    Ok(Some(_)) => {
                        result = Err(ExecError::Pthread(
                            "worker attempted to exit the guest process",
                        ));
                        break;
                    }
                    Err(error) => {
                        result = Err(error);
                        break;
                    }
                }
            }
            if result.is_err() {
                self.unwind_active_guest_callbacks();
            }
            self.threads.active = MAIN;
            std::mem::swap(&mut self.cpu, &mut main);
            self.memory.reservation = None;
            if let Err(error) = result {
                let entry = self.threads.workers[&id].entry;
                self.abandon_faulted_worker(id);
                if let Some(status) = self.threads.main_status.take() {
                    self.cpu.x[0] = status;
                }
                return Err(ExecError::GuestWorkerFault {
                    thread: id,
                    entry,
                    error: Box::new(error),
                });
            }
            if let Some(value) = finished {
                self.pthread_finish_worker(id, value)?;
            } else {
                self.threads.workers.get_mut(&id).unwrap().cpu = Some(main);
                if !self.threads.waiting(id) {
                    self.threads.ready.push_back(id);
                }
            }
            if let Some(status) = self.threads.main_status.take() {
                self.cpu.x[0] = status;
            }
        }
        self.service_guest_stub_waiters()?;
        if self.threads.main_waiting()
            && self.threads.ready.is_empty()
            && self.threads.next_sleep_deadline().is_none()
        {
            return Err(ExecError::Pthread(
                "deadlock: no runnable thread can wake the main thread",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{cpu::CpuState, memory::GuestMemory, stubs::StubRegistry};

    #[test]
    fn fast_main_wait_state_tracks_removal_and_callback_unwind() {
        let mut threads = Threads::default();
        for other in 2..12 {
            threads.blocked.push_back((other, Wait::Mutex(0x800)));
        }
        assert!(!threads.main_waiting());
        threads.park(Wait::Mutex(0x1000));
        assert!(threads.main_waiting());
        threads.blocked.discard_thread(2);
        assert!(threads.main_waiting());
        assert_eq!(
            threads.blocked.remove(threads.blocked.len() - 1).unwrap().0,
            MAIN
        );
        assert!(!threads.main_waiting());
        threads.park(Wait::Mutex(0x1000));
        threads.discard_callback_wait();
        assert!(!threads.main_waiting());
        assert_eq!(threads.blocked.len(), 9);
    }

    #[test]
    fn wait_generation_tracks_parking_waking_and_unwind() {
        let mut threads = Threads::default();
        let initial = threads.blocked.generation;
        threads.active = 2;
        threads.park(Wait::Mutex(0x1000));
        assert_ne!(threads.blocked.generation, initial);
        assert!(threads.waiting(2));
        let parked = threads.blocked.generation;
        assert!(threads.blocked.remove(99).is_none());
        assert_eq!(threads.blocked.generation, parked);
        assert_eq!(threads.blocked.remove(0).unwrap().0, 2);
        assert_ne!(threads.blocked.generation, parked);
        assert!(!threads.waiting(2));
        threads.park(Wait::Mutex(0x1000));
        let reparked = threads.blocked.generation;
        threads.discard_callback_wait();
        assert_ne!(threads.blocked.generation, reparked);
        assert!(!threads.waiting(2));
    }
    fn worker_fault_fixture() -> Machine {
        let mut memory = GuestMemory::new();
        memory.map_region(0x1000, 0x1000);
        // Independent, valid host-invoked callback.
        memory.write_u32(0x1000, 0x5280_0540).unwrap(); // MOV W0,#42
        memory.write_u32(0x1004, 0xd65f_03c0).unwrap(); // RET

        // Worker first clobbers LR, then reaches PC=LR=0.
        memory.write_u32(0x1040, 0xaa1f_03fe).unwrap(); // MOV X30,XZR
        memory.write_u32(0x1044, 0xd65f_03c0).unwrap(); // RET
        let mut m = Machine::new(
            CpuState::new(0x1000, 0),
            memory,
            StubRegistry::default(),
            vec![],
        );
        m.pthread_call("pthread_create", [0x1100, 0, 0x1040, 0, 0, 0, 0, 0], 0x1000)
            .unwrap();
        assert_eq!(m.cpu.x[0], 0);
        m.next_thread_slice = 0;
        m
    }

    #[test]
    fn faulted_worker_error_does_not_repeat_in_an_unrelated_callback() {
        let mut m = worker_fault_fixture();
        let id = m.memory.read_u64(0x1100).unwrap();
        let stack = m.threads.workers[&id].stack;
        let err = m.call_guest_callback(0x1000, &[], &[], 20).unwrap_err();
        assert!(
            err.to_string().contains("guest memory read/write at 0x0"),
            "{err}"
        );
        // Force a new slice before the second independent callback, so it
        // cannot accidentally pass by finishing before the stale worker runs.
        m.next_thread_slice = 0;
        assert_eq!(m.call_guest_callback(0x1000, &[], &[], 20), Ok(42));
        assert!(err.to_string().contains("entry=0x1040"), "{err}");
        assert!(err.to_string().contains("source=0x1044"), "{err}");
        assert!(
            !m.memory.is_scratch_base(stack),
            "dead stack must be released"
        );
        m.pthread_call("pthread_join", [id, 0x1110, 0, 0, 0, 0, 0, 0], 0x1000)
            .unwrap();
        assert_eq!(m.cpu.x[0], ESRCH);
    }

    #[test]
    fn faulted_worker_does_not_complete_a_parked_cpp_join_as_success() {
        let mut m = worker_fault_fixture();
        let id = m.memory.read_u64(0x1100).unwrap();
        m.pthread_call(
            "__ZNSt3__16thread4joinEv",
            [0x1100, 0, 0, 0, 0, 0, 0, 0],
            0x1000,
        )
        .unwrap();
        assert!(m.threads.main_waiting());
        assert!(
            m.pump_pthreads().is_err(),
            "originating worker error is returned"
        );
        assert!(
            !m.threads.main_waiting(),
            "broken join cannot persist into future callbacks"
        );
        assert_eq!(
            m.memory.read_u64(0x1100).unwrap(),
            id,
            "bad thread was never joined"
        );
        assert_eq!(m.call_guest_callback(0x1000, &[], &[], 20), Ok(42));
    }

    #[test]
    fn cxx_join_keeps_handle_until_the_guest_tls_destructor_finishes() {
        let start = 0x1000;
        let destructor = 0x1040;
        let object = 0x1100;
        let observed = object + 8;
        let key_out = 0x1120;
        let argument = 0x1140;
        let stub = 0x1800;
        let mut memory = GuestMemory::new();
        memory.map_region(start, 0x1000);
        // Worker: ldp x0,x1,[x0]; b pthread_setspecific. The guest import
        // returns to the worker sentinel, triggering genuine TLS cleanup.
        memory.write_u32(start, 0xa940_0400).unwrap();
        memory.write_u32(start + 4, 0x1400_01ff).unwrap();
        // Destructor: ldr x1,[x0]; str x1,[x0,#8]; ret.
        // Snapshot the handle while the destructor is still in flight.
        memory.write_u32(destructor, 0xf940_0001).unwrap();
        memory.write_u32(destructor + 4, 0xf900_0401).unwrap();
        memory.write_u32(destructor + 8, 0xd65f_03c0).unwrap();
        let mut m = Machine::new(
            CpuState::new(start, 0),
            memory,
            StubRegistry::with_builtins(),
            vec![crate::stubs::ResolvedImport {
                name: "_pthread_setspecific".into(),
                library: None,
                stub_addr: stub,
                known: true,
            }],
        );
        let call = |m: &mut Machine, op: &str, a: [u64; 4]| {
            m.pthread_call(op, [a[0], a[1], a[2], a[3], 0, 0, 0, 0], start)
        };
        call(&mut m, "pthread_key_create", [key_out, destructor, 0, 0]).unwrap();
        assert_eq!(m.cpu.x[0], 0);
        let key = m.memory.read_u64(key_out).unwrap();
        m.memory.write_u64(argument, key).unwrap();
        m.memory.write_u64(argument + 8, object).unwrap();
        call(&mut m, "pthread_create", [object, 0, start, argument]).unwrap();
        assert_eq!(m.cpu.x[0], 0);
        let handle = m.memory.read_u64(object).unwrap();
        assert_ne!(handle, 0);

        call(&mut m, "__ZNSt3__16thread4joinEv", [object, 0, 0, 0]).unwrap();
        assert!(m.threads.main_waiting());
        assert_eq!(m.memory.read_u64(object).unwrap(), handle);
        assert_eq!(m.memory.read_u64(observed).unwrap(), 0);

        m.pump_pthreads().unwrap();
        assert!(!m.threads.main_waiting());
        assert_eq!(m.memory.read_u64(observed).unwrap(), handle);
        assert_eq!(m.memory.read_u64(object).unwrap(), 0);
        assert!(!m.threads.workers.contains_key(&handle));
    }

    #[test]
    fn pthread_condition_wait_releases_lock_and_resumes_only_after_signal() {
        let mut memory = GuestMemory::new();
        memory.map_region(0x1000, 0x1000);
        memory.write_u32(0x1000, 0xd65f03c0).unwrap();
        let mut m = Machine::new(
            CpuState::new(0x1000, 0),
            memory,
            StubRegistry::with_builtins(),
            vec![],
        );
        let mutex = 0x1100;
        let cond = 0x1180;
        let tid_out = 0x1200;
        let call = |m: &mut Machine, op: &str, x: u64, y: u64, z: u64| {
            m.pthread_call(op, [x, y, z, 0, 0, 0, 0, 0], 0x1000)
                .unwrap();
        };
        call(&mut m, "pthread_mutex_init", mutex, 0, 0);
        call(&mut m, "pthread_cond_init", cond, 0, 0);
        call(&mut m, "pthread_create", tid_out, 0, 0x1000);
        let tid = m.memory.read_u64(tid_out).unwrap();
        call(&mut m, "pthread_mutex_lock", mutex, 0, 0);
        call(&mut m, "pthread_cond_wait", cond, mutex, 0);
        assert!(m.threads.main_waiting());
        m.threads.active = tid;
        call(&mut m, "pthread_mutex_lock", mutex, 0, 0);
        assert_eq!(m.cpu.x[0], 0);
        call(&mut m, "pthread_cond_signal", cond, 0, 0);
        assert!(
            m.threads.main_waiting(),
            "the signaller still owns the mutex"
        );
        call(&mut m, "pthread_mutex_unlock", mutex, 0, 0);
        assert!(!m.threads.main_waiting(), "the waiter reacquired the mutex");
        m.threads.active = 1;
        call(&mut m, "pthread_mutex_unlock", mutex, 0, 0);
        assert_eq!(m.cpu.x[0], 0);
    }
}
