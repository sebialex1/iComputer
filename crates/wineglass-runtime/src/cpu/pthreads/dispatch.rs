//! libdispatch emulation on top of the cooperative guest scheduler.
//!
//! Every queued job runs on its own detached guest worker. Serial queues run
//! one job at a time (FIFO), concurrent queues run jobs in parallel, barriers
//! run exclusively. There is no host thread: the "main queue" is a serial
//! queue serviced by a worker, not by the guest's main thread. Handles for
//! queues, groups and semaphores are 64-byte slots in guest scratch memory
//! and are never recycled (dispatch_release is a no-op).
use super::sync_extra::{dispatch_timeout, Extra};
use super::{ExecError, Machine, Wait, EAGAIN, EINVAL};
use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const SLOT: u64 = 64;
const SLAB: u64 = 1 << 20;
const MAX_SLABS: usize = 16;
const FOREVER: u64 = u64::MAX;
const CONTINUOUS_TAG: u64 = 1 << 63;
const WALL_CLOCK_BIT: u64 = 1 << 62;
const WALL_NOW: u64 = !1;
const MAX_BLOCK_COPY: u64 = 4096;
const INTERNAL_GROUP: u64 = 1 << 62;

#[derive(Clone, Copy, Default)]
pub(super) struct Item {
    func: u64,
    ctx: u64,
    arg2: Option<u64>,
    group: u64,
    barrier: bool,
    sync_waiter: u64,
    copy: u64,
}

#[derive(Clone, Copy)]
pub(super) struct Job {
    queue: u64,
    group: u64,
    barrier: bool,
    sync_waiter: u64,
    copy: u64,
}

#[derive(Default)]
pub(super) struct Queue {
    concurrent: bool,
    pub(super) running: usize,
    exclusive: bool,
    pending: VecDeque<Item>,
    label: u64,
}

pub(super) struct Semaphore {
    pub(super) value: i64,
}

#[derive(Default)]
struct Group {
    count: i64,
    notifies: Vec<(u64, Item)>,
}

#[derive(Default)]
pub(super) struct Dispatch {
    pub(super) queues: BTreeMap<u64, Queue>,
    main_queue: u64,
    globals: BTreeMap<u64, u64>,
    pub(super) sems: BTreeMap<u64, Semaphore>,
    groups: BTreeMap<u64, Group>,
    pub(super) timers: Vec<(Instant, u64, Item)>,
    cell: u64,
    slabs: Vec<(u64, u64)>,
    next_internal: u64,
}

impl Dispatch {
    pub(super) fn next_timer(&self) -> Option<Instant> {
        self.timers.iter().map(|&(when, ..)| when).min()
    }
}

/// Time until a dispatch_time_t, or None for DISPATCH_TIME_FOREVER.
fn when_to_wait(when: u64) -> Option<Duration> {
    let uptime = |target: u64| {
        Duration::from_nanos(target.saturating_sub(wineglass_host::monotonic_nanos()))
    };
    match when {
        FOREVER => None,
        0 => Some(Duration::ZERO),
        WALL_NOW => Some(Duration::ZERO),
        v if v & CONTINUOUS_TAG == 0 => Some(uptime(v)),
        v if v & WALL_CLOCK_BIT == 0 => Some(uptime(v & !CONTINUOUS_TAG)),
        v => {
            let target = Duration::from_nanos(v.wrapping_neg());
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default();
            Some(target.saturating_sub(now))
        }
    }
}

impl Machine {
    fn dispatch_handle(&mut self) -> Option<u64> {
        let d = &mut self.threads.dispatch;
        if let Some(&(base, used)) = d.slabs.last() {
            if used + SLOT <= SLAB {
                d.slabs.last_mut().unwrap().1 += SLOT;
                return Some(base + used);
            }
        }
        if d.slabs.len() >= MAX_SLABS {
            return None;
        }
        let base = self.memory.allocate_scratch(SLAB)?;
        self.threads.dispatch.slabs.push((base, SLOT));
        Some(base)
    }

    fn dispatch_new_queue(&mut self, concurrent: bool, label: &str) -> Option<u64> {
        let handle = self.dispatch_handle()?;
        let mut label_ptr = 0;
        if !label.is_empty() {
            let mut bytes = label.as_bytes().to_vec();
            bytes.push(0);
            if let Some(slot) = self.memory.allocate_scratch(bytes.len() as u64) {
                if self.memory.write_bytes(slot, &bytes).is_ok() {
                    label_ptr = slot;
                } else {
                    self.memory.release_scratch(slot);
                }
            }
        }
        self.threads.dispatch.queues.insert(
            handle,
            Queue {
                concurrent,
                label: label_ptr,
                ..Queue::default()
            },
        );
        Some(handle)
    }

    /// Copy a block literal so it outlives the caller's stack frame, and
    /// return (invoke function, block pointer, scratch to free).
    fn dispatch_block(&mut self, block: u64) -> Option<(u64, u64, u64)> {
        let invoke = self.memory.read_u64(block.checked_add(16)?).ok()?;
        let descriptor = self.memory.read_u64(block.checked_add(24)?).unwrap_or(0);
        let size = if descriptor != 0 {
            self.memory.read_u64(descriptor + 8).unwrap_or(0)
        } else {
            0
        }
        .clamp(32, MAX_BLOCK_COPY);
        let bytes = self.memory.read_bytes(block, size as usize).ok()?;
        let copy = self.memory.allocate_scratch(size)?;
        self.memory.write_bytes(copy, &bytes).ok()?;
        Some((invoke, copy, copy))
    }

    fn dispatch_enqueue(&mut self, queue: u64, item: Item, delay: Option<Duration>) {
        let Some(q) = self.threads.dispatch.queues.get_mut(&queue) else {
            self.dispatch_drop_item(item);
            return;
        };
        match delay.filter(|d| !d.is_zero()) {
            Some(delay) => {
                if let Some(when) = Instant::now().checked_add(delay) {
                    self.threads.dispatch.timers.push((when, queue, item));
                }
            }
            None => {
                q.pending.push_back(item);
                self.dispatch_pump();
            }
        }
    }

    /// An item that can never run still releases its group and sync waiter.
    fn dispatch_drop_item(&mut self, item: Item) {
        if item.copy != 0 {
            self.memory.release_scratch(item.copy);
        }
        self.dispatch_complete(item.group, item.sync_waiter);
    }

    fn dispatch_complete(&mut self, group: u64, sync_waiter: u64) {
        if group != 0 {
            self.dispatch_group_leave(group);
        }
        if sync_waiter != 0 {
            if let Some(index) = self
                .threads
                .blocked
                .iter()
                .position(|&(id, wait)| id == sync_waiter && matches!(wait, Wait::DispatchSync))
            {
                self.threads.blocked.remove(index);
                self.threads.resume(sync_waiter, Some(0));
            }
        }
    }

    fn dispatch_group_leave(&mut self, group: u64) {
        let Some(g) = self.threads.dispatch.groups.get_mut(&group) else {
            return;
        };
        g.count -= 1;
        if g.count > 0 {
            return;
        }
        g.count = 0;
        let notifies = std::mem::take(&mut g.notifies);
        while let Some(index) = self.threads.blocked.iter().position(
            |&(_, wait)| matches!(wait, Wait::DispatchGroup { addr, .. } if addr == group),
        ) {
            let (id, _) = self.threads.blocked.remove(index).unwrap();
            self.threads.resume(id, Some(0));
        }
        if group & INTERNAL_GROUP != 0 {
            self.threads.dispatch.groups.remove(&group);
        }
        for (queue, item) in notifies {
            self.dispatch_enqueue(queue, item, None);
        }
    }

    fn dispatch_start(&mut self, queue: u64, item: Item) -> u64 {
        if self.threads.dispatch.cell == 0 {
            match self.memory.allocate_scratch(8) {
                Some(cell) => self.threads.dispatch.cell = cell,
                None => return EAGAIN,
            }
        }
        let cell = self.threads.dispatch.cell;
        let status = self.pthread_create(cell, 0, item.func, item.ctx);
        if status != 0 {
            return status;
        }
        let id = self.memory.read_u64(cell).unwrap_or(0);
        if let Some(worker) = self.threads.workers.get_mut(&id) {
            worker.detached = true;
            worker.job = Some(Job {
                queue,
                group: item.group,
                barrier: item.barrier,
                sync_waiter: item.sync_waiter,
                copy: item.copy,
            });
            if let (Some(cpu), Some(arg2)) = (worker.cpu.as_mut(), item.arg2) {
                cpu.x[1] = arg2;
            }
        }
        0
    }

    /// Start every queued item that its queue's rules allow.
    pub(super) fn dispatch_pump(&mut self) {
        let keys: Vec<u64> = self.threads.dispatch.queues.keys().copied().collect();
        for key in keys {
            loop {
                let Some(q) = self.threads.dispatch.queues.get(&key) else {
                    break;
                };
                let Some(&item) = q.pending.front() else {
                    break;
                };
                let blocked = q.exclusive
                    || if item.barrier || !q.concurrent {
                        q.running > 0
                    } else {
                        false
                    };
                if blocked {
                    break;
                }
                let invalid = item.func == 0;
                let status = if invalid {
                    EINVAL
                } else {
                    self.dispatch_start(key, item)
                };
                let q = self.threads.dispatch.queues.get_mut(&key).unwrap();
                match status {
                    0 => {
                        q.pending.pop_front();
                        q.running += 1;
                        q.exclusive = item.barrier && q.concurrent;
                    }
                    EAGAIN => return, // out of worker slots; retried on next completion
                    _ => {
                        q.pending.pop_front();
                        self.dispatch_drop_item(item);
                    }
                }
            }
        }
    }

    pub(super) fn dispatch_job_done(&mut self, job: Job) {
        if let Some(q) = self.threads.dispatch.queues.get_mut(&job.queue) {
            q.running = q.running.saturating_sub(1);
            if job.barrier {
                q.exclusive = false;
            }
        }
        if job.copy != 0 {
            self.memory.release_scratch(job.copy);
        }
        self.dispatch_complete(job.group, job.sync_waiter);
        self.dispatch_pump();
    }

    pub(super) fn dispatch_fire_timers(&mut self, now: Instant) {
        let mut due = Vec::new();
        self.threads.dispatch.timers.retain(|&entry| {
            if entry.0 <= now {
                due.push(entry);
                false
            } else {
                true
            }
        });
        for (_, queue, item) in due {
            self.dispatch_enqueue(queue, item, None);
        }
    }

    fn queue_is_idle(&self, queue: u64) -> bool {
        self.threads.dispatch.queues.get(&queue).is_some_and(|q| {
            q.pending.is_empty() && !q.exclusive && (q.concurrent || q.running == 0)
        })
    }

    pub(super) fn dispatch_extra_call(
        &mut self,
        op: &str,
        args: [u64; 8],
    ) -> Result<Extra, ExecError> {
        let [a, b, c, d, ..] = args;
        let active = self.threads.active;
        let status = match op {
            "dispatch_queue_create" | "dispatch_queue_create_with_target" => {
                let label = if a == 0 {
                    String::new()
                } else {
                    self.memory.read_cstring(a, 256).unwrap_or_default()
                };
                self.dispatch_new_queue(b != 0, &label).unwrap_or(0)
            }
            "dispatch_queue_attr_make_with_qos_class"
            | "dispatch_queue_attr_make_initially_inactive"
            | "dispatch_queue_attr_make_with_autorelease_frequency" => a,
            "dispatch_get_main_queue" => {
                if self.threads.dispatch.main_queue == 0 {
                    self.threads.dispatch.main_queue = self
                        .dispatch_new_queue(false, "com.apple.main-thread")
                        .unwrap_or(0);
                }
                self.threads.dispatch.main_queue
            }
            "dispatch_get_global_queue" => {
                if let Some(&queue) = self.threads.dispatch.globals.get(&a) {
                    queue
                } else {
                    let queue = self
                        .dispatch_new_queue(true, "com.apple.root.default-qos")
                        .unwrap_or(0);
                    self.threads.dispatch.globals.insert(a, queue);
                    queue
                }
            }
            "dispatch_queue_get_label" => {
                self.threads.dispatch.queues.get(&a).map_or(0, |q| q.label)
            }
            "dispatch_retain"
            | "dispatch_release"
            | "dispatch_suspend"
            | "dispatch_resume"
            | "dispatch_set_target_queue"
            | "dispatch_activate" => 0,
            "dispatch_async" | "dispatch_barrier_async" => {
                self.dispatch_submit_block(a, b, 0, op.contains("barrier"), 0)
            }
            "dispatch_async_f" | "dispatch_barrier_async_f" => {
                let item = Item {
                    func: c,
                    ctx: b,
                    barrier: op.contains("barrier"),
                    ..Item::default()
                };
                self.dispatch_enqueue(a, item, None);
                0
            }
            "dispatch_after" => {
                // (when, queue, block)
                self.dispatch_submit_block(b, c, 0, false, a)
            }
            "dispatch_after_f" if a == FOREVER => 0,
            "dispatch_after_f" => {
                // (when, queue, ctx, fn)
                let item = Item {
                    func: d,
                    ctx: c,
                    ..Item::default()
                };
                self.dispatch_enqueue(b, item, when_to_wait(a));
                0
            }
            "dispatch_group_async" => self.dispatch_submit_block(b, c, a, false, 0),
            "dispatch_group_async_f" => {
                self.dispatch_group_enter(a);
                let item = Item {
                    func: d,
                    ctx: c,
                    group: a,
                    ..Item::default()
                };
                self.dispatch_enqueue(b, item, None);
                0
            }
            "dispatch_sync"
            | "dispatch_barrier_sync"
            | "dispatch_sync_f"
            | "dispatch_barrier_sync_f" => {
                let (func, ctx) = if op.ends_with("_f") {
                    (c, b)
                } else {
                    match self.memory.read_u64(b.wrapping_add(16)) {
                        Ok(invoke) => (invoke, b),
                        Err(_) => return Ok(Extra::Status(0)),
                    }
                };
                if !self.threads.dispatch.queues.contains_key(&a) || func == 0 {
                    return Ok(Extra::Status(0));
                }
                if self.queue_is_idle(a) {
                    // GCD also runs sync work on the caller when the queue is
                    // idle. The caller's own block is still live: no copy.
                    return Ok(Extra::Tail {
                        func,
                        x0: ctx,
                        x1: 0,
                    });
                }
                let item = Item {
                    func,
                    ctx,
                    barrier: op.contains("barrier"),
                    sync_waiter: active,
                    ..Item::default()
                };
                self.threads.park(Wait::DispatchSync);
                self.dispatch_enqueue(a, item, None);
                0
            }
            "dispatch_once" => {
                if a == 0 || !self.memory.is_mapped(a, 8) {
                    return Ok(Extra::Status(0));
                }
                if self.memory.read_u64(a) == Ok(0) {
                    self.memory.write_u64(a, u64::MAX)?;
                    if let Ok(invoke) = self.memory.read_u64(b.wrapping_add(16)) {
                        return Ok(Extra::Tail {
                            func: invoke,
                            x0: b,
                            x1: 0,
                        });
                    }
                }
                0
            }
            "dispatch_apply" | "dispatch_apply_f" => {
                // (iterations, queue, block) / (iterations, queue, ctx, fn)
                let (func, ctx, copy) = if op == "dispatch_apply_f" {
                    (d, c, 0)
                } else {
                    match self.dispatch_block(c) {
                        Some(parts) => parts,
                        None => return Ok(Extra::Status(0)),
                    }
                };
                if a == 0 || !self.threads.dispatch.queues.contains_key(&b) {
                    if copy != 0 {
                        self.memory.release_scratch(copy);
                    }
                    return Ok(Extra::Status(0));
                }
                self.threads.dispatch.next_internal += 1;
                let group = INTERNAL_GROUP | self.threads.dispatch.next_internal;
                self.threads.dispatch.groups.insert(
                    group,
                    Group {
                        count: a as i64,
                        ..Group::default()
                    },
                );
                self.threads.park(Wait::DispatchGroup {
                    addr: group,
                    deadline: None,
                });
                // The shared copy is released by the last iteration.
                let mut iterations = Vec::new();
                for i in 0..a {
                    iterations.push(Item {
                        func,
                        ctx,
                        arg2: Some(i),
                        group,
                        copy: if i + 1 == a { copy } else { 0 },
                        ..Item::default()
                    });
                }
                for item in iterations {
                    self.dispatch_enqueue(b, item, None);
                }
                0
            }
            "dispatch_group_create" => {
                let Some(handle) = self.dispatch_handle() else {
                    return Ok(Extra::Status(0));
                };
                self.threads
                    .dispatch
                    .groups
                    .insert(handle, Group::default());
                handle
            }
            "dispatch_group_enter" => {
                self.dispatch_group_enter(a);
                0
            }
            "dispatch_group_leave" => {
                self.dispatch_group_leave(a);
                0
            }
            "dispatch_group_wait" => match self.threads.dispatch.groups.get(&a) {
                Some(g) if g.count > 0 => match when_to_wait(b) {
                    Some(wait) if wait.is_zero() => dispatch_timeout(),
                    wait => {
                        let deadline = wait.and_then(|w| Instant::now().checked_add(w));
                        self.threads.park(Wait::DispatchGroup { addr: a, deadline });
                        0
                    }
                },
                _ => 0,
            },
            "dispatch_group_notify" | "dispatch_group_notify_f" => {
                let item = if op.ends_with("_f") {
                    Item {
                        func: d,
                        ctx: c,
                        ..Item::default()
                    }
                } else {
                    let Some((func, ctx, copy)) = self.dispatch_block(c) else {
                        return Ok(Extra::Status(0));
                    };
                    Item {
                        func,
                        ctx,
                        copy,
                        ..Item::default()
                    }
                };
                match self.threads.dispatch.groups.get_mut(&a) {
                    Some(g) if g.count > 0 => g.notifies.push((b, item)),
                    _ => self.dispatch_enqueue(b, item, None),
                }
                0
            }
            "dispatch_semaphore_create" => {
                let value = a as i64;
                if value < 0 {
                    return Ok(Extra::Status(0));
                }
                let Some(handle) = self.dispatch_handle() else {
                    return Ok(Extra::Status(0));
                };
                self.threads
                    .dispatch
                    .sems
                    .insert(handle, Semaphore { value });
                handle
            }
            "dispatch_semaphore_wait" => {
                let Some(sem) = self.threads.dispatch.sems.get_mut(&a) else {
                    return Ok(Extra::Status(0));
                };
                sem.value -= 1;
                if sem.value >= 0 {
                    0
                } else {
                    match when_to_wait(b) {
                        Some(wait) if wait.is_zero() => {
                            sem.value += 1;
                            dispatch_timeout()
                        }
                        wait => {
                            let deadline = wait.and_then(|w| Instant::now().checked_add(w));
                            self.threads
                                .park(Wait::DispatchSemaphore { addr: a, deadline });
                            0
                        }
                    }
                }
            }
            "dispatch_semaphore_signal" => {
                let Some(sem) = self.threads.dispatch.sems.get_mut(&a) else {
                    return Ok(Extra::Status(0));
                };
                sem.value += 1;
                if sem.value > 0 {
                    0
                } else if let Some(index) = self.threads.blocked.iter().position(
                    |&(_, wait)| matches!(wait, Wait::DispatchSemaphore { addr, .. } if addr == a),
                ) {
                    let (id, _) = self.threads.blocked.remove(index).unwrap();
                    self.threads.resume(id, Some(0));
                    1 // a waiting thread was woken
                } else {
                    0
                }
            }
            _ => return Ok(Extra::Unknown),
        };
        Ok(Extra::Status(status))
    }

    fn dispatch_group_enter(&mut self, group: u64) {
        if let Some(g) = self.threads.dispatch.groups.get_mut(&group) {
            g.count += 1;
        }
    }

    /// Shared body of the block-taking async variants. `when` is a
    /// dispatch_time_t (0 = run now).
    fn dispatch_submit_block(
        &mut self,
        queue: u64,
        block: u64,
        group: u64,
        barrier: bool,
        when: u64,
    ) -> u64 {
        if when == FOREVER {
            return 0; // DISPATCH_TIME_FOREVER: never fires
        }
        let Some((func, ctx, copy)) = self.dispatch_block(block) else {
            return 0;
        };
        if group != 0 {
            self.dispatch_group_enter(group);
        }
        let item = Item {
            func,
            ctx,
            group,
            barrier,
            copy,
            ..Item::default()
        };
        let delay = if when == 0 { None } else { when_to_wait(when) };
        self.dispatch_enqueue(queue, item, delay);
        0
    }
}
