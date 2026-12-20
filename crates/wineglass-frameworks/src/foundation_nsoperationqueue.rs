//! NSOperationQueue: queue state, scheduling model, observable selectors and
//! real operation execution.
//!
//! The guest runtime has a single cooperative guest thread, so a concurrent
//! NSOperationQueue has nothing to schedule against. What is implemented here
//! is the documented *observable* model — admission order, operation
//! accounting, concurrency accounting, suspension, cancellation and the
//! property round-trips — plus a deterministic drain: whenever a message makes
//! work runnable (`-addOperation:`, `-addOperations:waitUntilFinished:`,
//! `-setSuspended:NO`) the queue starts every operation [`Queue::next_startable`]
//! allows and invokes each operation's body as a guest call. An
//! `NSBlockOperation` runs its execution blocks (and any due completion block)
//! through their block invoke pointers; any other operation is started by
//! calling its own guest `-start` implementation. Operations whose bodies
//! return are then retired from the queue.
//!
//! The drain is synchronous, so `-waitUntilAllOperationsAreFinished` has
//! nothing left to wait for once the adding message has returned, and it never
//! blocks the guest thread. An operation with no runnable body (an unknown
//! class with no guest `-start`, or a block whose invoke pointer cannot be
//! read) is reported through the ranked missing-API log and retired rather than
//! left in a state a guest could wait on forever.

// ---- standalone-core-begin ----
// Everything between the markers depends on nothing from the crate; a harness
// compiles this region on its own to run the unit tests below.

use std::collections::HashMap;

/// `NSOperationQueueDefaultMaxConcurrentOperationCount`; negative means "no
/// limit", the documented default for `+[NSOperationQueue new]`.
pub const DEFAULT_MAX_CONCURRENT: i64 = -1;
/// `NSQualityOfServiceDefault`.
pub const DEFAULT_QOS: i64 = -1;
/// Bound on distinct selectors the missing-API log keeps.
pub const MAX_MISSING_ENTRIES: usize = 64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OpState {
    Pending,
    Running,
    Finished,
}

/// Minimal per-operation bookkeeping. Operations are opaque object ids: the
/// queue only tracks lifecycle, exactly as NSOperationQueue does for
/// subclasses it has never seen.
#[derive(Clone, Debug)]
pub struct Operation {
    pub id: u64,
    pub state: OpState,
    pub cancelled: bool,
}

#[derive(Clone, Debug)]
pub struct Queue {
    ops: Vec<Operation>,
    max_concurrent: i64,
    suspended: bool,
    name: Option<String>,
    qos: i64,
    underlying: u64,
}

impl Default for Queue {
    fn default() -> Self {
        Self {
            ops: Vec::new(),
            max_concurrent: DEFAULT_MAX_CONCURRENT,
            suspended: false,
            name: None,
            qos: DEFAULT_QOS,
            underlying: 0,
        }
    }
}

impl Queue {
    fn position(&self, id: u64) -> Option<usize> {
        self.ops.iter().position(|op| op.id == id)
    }

    /// `-addOperation:`. A nil operation is ignored; re-adding an operation
    /// already in the queue is a no-op (NSOperation can only be enqueued once).
    pub fn add(&mut self, id: u64) -> bool {
        if id == 0 || self.position(id).is_some() {
            return false;
        }
        self.ops.push(Operation {
            id,
            state: OpState::Pending,
            cancelled: false,
        });
        true
    }

    /// `-operationCount`: operations in the queue, queued or executing, but
    /// not finished or cancelled-before-start. Finished work is removed, so a
    /// guest that polls the count sees it reach zero.
    pub fn operation_count(&self) -> usize {
        self.ops.len()
    }

    /// `-operations`: the queue contents in admission order.
    pub fn operation_ids(&self) -> Vec<u64> {
        self.ops.iter().map(|op| op.id).collect()
    }

    pub fn max_concurrent(&self) -> i64 {
        self.max_concurrent
    }

    /// `-setMaxConcurrentOperationCount:`. Values below the documented default
    /// sentinel normalise to it; zero is honoured literally as "no operation
    /// may run concurrently", which leaves work queued.
    pub fn set_max_concurrent(&mut self, value: i64) {
        self.max_concurrent = if value < DEFAULT_MAX_CONCURRENT {
            DEFAULT_MAX_CONCURRENT
        } else {
            value
        };
    }

    pub fn is_suspended(&self) -> bool {
        self.suspended
    }

    /// `-setSuspended:`. Suspension stops *starting* operations; operations
    /// already running are unaffected, per the documented semantics.
    pub fn set_suspended(&mut self, suspended: bool) {
        self.suspended = suspended;
    }

    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    pub fn set_name(&mut self, name: Option<String>) {
        self.name = name.filter(|n| !n.is_empty());
    }

    pub fn qos(&self) -> i64 {
        self.qos
    }

    pub fn set_qos(&mut self, qos: i64) {
        self.qos = qos;
    }

    pub fn underlying(&self) -> u64 {
        self.underlying
    }

    pub fn set_underlying(&mut self, queue: u64) {
        self.underlying = queue;
    }

    /// `-cancelAllOperations`: calls `-cancel` on every operation in the queue,
    /// executing or not. Cancelling does not remove operations from the queue:
    /// a queued operation is only finished once the queue tries to start it
    /// and `-start` exits on the cancellation, so the count drops on the next
    /// scheduling pass, not here.
    pub fn cancel_all(&mut self) {
        for op in &mut self.ops {
            op.cancelled = true;
        }
    }

    fn running(&self) -> usize {
        self.ops
            .iter()
            .filter(|op| op.state == OpState::Running)
            .count()
    }

    /// Finish operations that were cancelled before they could start, which is
    /// what a started queue does as soon as it reaches them.
    fn retire_cancelled(&mut self) {
        self.ops
            .retain(|op| !(op.cancelled && op.state == OpState::Pending));
    }

    /// The next operations the queue would start, in admission order, bounded
    /// by the concurrency limit. Each returned id is marked running.
    pub fn next_startable(&mut self) -> Vec<u64> {
        self.retire_cancelled();
        if self.suspended {
            return Vec::new();
        }
        let slots = if self.max_concurrent < 0 {
            usize::MAX
        } else {
            (self.max_concurrent as usize).saturating_sub(self.running())
        };
        if slots == 0 {
            return Vec::new();
        }
        let mut started = Vec::new();
        for op in &mut self.ops {
            if started.len() >= slots {
                break;
            }
            if op.state == OpState::Pending && !op.cancelled {
                op.state = OpState::Running;
                started.push(op.id);
            }
        }
        started
    }

    /// Report an operation as finished (its body completed or it was
    /// cancelled). Returns whether the queue changed.
    pub fn finish(&mut self, id: u64) -> bool {
        let Some(index) = self.position(id) else {
            return false;
        };
        if self.ops[index].state == OpState::Finished {
            return false;
        }
        self.ops.remove(index);
        true
    }

    /// Operations still queued or running.
    pub fn pending(&self) -> usize {
        self.ops.len()
    }

    pub fn is_main_queue_serial(&self) -> bool {
        self.max_concurrent == 1
    }
}

/// All queue objects, plus the `+mainQueue` singleton id.
#[derive(Default)]
pub struct Registry {
    queues: HashMap<u64, Queue>,
    main: u64,
}

impl Registry {
    /// Queue state for an object id, created with defaults on first use.
    pub fn queue(&mut self, id: u64) -> Option<&mut Queue> {
        if id == 0 {
            return None;
        }
        Some(self.queues.entry(id).or_default())
    }

    pub fn is_main(&self, id: u64) -> bool {
        id != 0 && id == self.main
    }

    /// `+[NSOperationQueue mainQueue]`: one process-wide serial queue.
    pub fn main_queue(&mut self, mut alloc: impl FnMut() -> u64) -> u64 {
        if self.main != 0 {
            return self.main;
        }
        let id = alloc();
        if id == 0 {
            return 0;
        }
        let mut queue = Queue::default();
        queue.set_max_concurrent(1);
        self.queues.insert(id, queue);
        self.main = id;
        id
    }

    /// Forget every queue (test and session-reset hook).
    pub fn clear(&mut self) {
        self.queues.clear();
        self.main = 0;
    }
}

/// One unsupported selector, with the counters used to rank it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MissingEntry {
    pub selector: String,
    pub calls: u64,
    pub main_thread_calls: u64,
    pub first_call_site: u64,
}

impl MissingEntry {
    /// Main-thread hits weigh more: they stall startup or the UI thread.
    pub fn impact(&self) -> u64 {
        self.calls + self.main_thread_calls * 4
    }
}

/// Deduplicated, impact-ranked record of unsupported selectors on this class.
#[derive(Default)]
pub struct MissingLog {
    entries: Vec<MissingEntry>,
}

impl MissingLog {
    /// Record one hit. Returns a log line the first time a selector is seen,
    /// carrying its rank among the entries known so far.
    pub fn record(&mut self, selector: &str, on_main: bool, call_site: u64) -> Option<String> {
        if let Some(entry) = self.entries.iter_mut().find(|e| e.selector == selector) {
            entry.calls += 1;
            if on_main {
                entry.main_thread_calls += 1;
            }
            return None;
        }
        if self.entries.len() >= MAX_MISSING_ENTRIES {
            return None;
        }
        self.entries.push(MissingEntry {
            selector: selector.to_string(),
            calls: 1,
            main_thread_calls: u64::from(on_main),
            first_call_site: call_site,
        });
        let ranked = self.ranked();
        let rank = ranked.iter().position(|e| e.selector == selector)? + 1;
        let entry = ranked[rank - 1];
        Some(format!(
            "missing API ranked #{rank}/{} [sel] NSOperationQueue {selector} calls={} impact={} main={} first_site={call_site:#x}",
            ranked.len(),
            entry.calls,
            entry.impact(),
            entry.main_thread_calls
        ))
    }

    /// Highest impact first; ties broken by calls then selector for stable
    /// output.
    pub fn ranked(&self) -> Vec<&MissingEntry> {
        let mut v: Vec<&MissingEntry> = self.entries.iter().collect();
        v.sort_by(|a, b| {
            b.impact()
                .cmp(&a.impact())
                .then(b.calls.cmp(&a.calls))
                .then(a.selector.cmp(&b.selector))
        });
        v
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queue_with(ids: &[u64]) -> Queue {
        let mut q = Queue::default();
        for &id in ids {
            q.add(id);
        }
        q
    }

    #[test]
    fn add_operation_counts_and_ignores_nil_and_duplicates() {
        let mut q = Queue::default();
        assert_eq!(q.operation_count(), 0);
        assert!(!q.add(0), "nil operation must be ignored");
        assert!(q.add(7));
        assert!(!q.add(7), "re-adding a queued operation is a no-op");
        assert!(q.add(8));
        assert_eq!(q.operation_count(), 2);
        assert_eq!(q.operation_ids(), vec![7, 8], "admission order");
    }

    #[test]
    fn operations_snapshot_tracks_admission_order_and_finish() {
        let mut q = queue_with(&[10, 11, 12]);
        assert_eq!(q.operation_ids(), vec![10, 11, 12]);
        assert!(q.finish(11));
        assert_eq!(q.operation_ids(), vec![10, 12]);
        assert!(!q.finish(11), "finishing a departed operation is a no-op");
        assert!(!q.finish(0));
        assert_eq!(q.operation_count(), 2);
    }

    #[test]
    fn default_max_concurrent_starts_everything_in_admission_order() {
        let mut q = queue_with(&[1, 2, 3]);
        assert_eq!(q.max_concurrent(), DEFAULT_MAX_CONCURRENT);
        assert_eq!(q.next_startable(), vec![1, 2, 3]);
        assert!(
            q.next_startable().is_empty(),
            "running work is not restarted"
        );
        assert_eq!(q.operation_count(), 3, "running operations still count");
    }

    #[test]
    fn max_concurrent_limits_starts_and_finish_frees_a_slot() {
        let mut q = queue_with(&[1, 2, 3]);
        q.set_max_concurrent(2);
        assert_eq!(q.next_startable(), vec![1, 2]);
        assert!(q.next_startable().is_empty());
        assert!(q.finish(1));
        assert_eq!(q.next_startable(), vec![3]);
        assert_eq!(q.operation_count(), 2);
    }

    #[test]
    fn zero_max_concurrent_leaves_everything_queued() {
        let mut q = queue_with(&[1, 2]);
        q.set_max_concurrent(0);
        assert!(q.next_startable().is_empty());
        assert_eq!(q.pending(), 2);
        q.set_max_concurrent(-9);
        assert_eq!(q.max_concurrent(), DEFAULT_MAX_CONCURRENT, "clamped");
        assert_eq!(q.next_startable(), vec![1, 2]);
    }

    #[test]
    fn suspension_blocks_starts_and_resume_restores_them() {
        let mut q = queue_with(&[1, 2]);
        assert!(!q.is_suspended(), "queues start unsuspended");
        q.set_suspended(true);
        assert!(q.next_startable().is_empty());
        assert_eq!(q.pending(), 2);
        q.set_suspended(false);
        assert_eq!(q.next_startable(), vec![1, 2]);
    }

    #[test]
    fn suspension_does_not_disturb_running_operations() {
        let mut q = queue_with(&[1, 2]);
        q.set_max_concurrent(1);
        assert_eq!(q.next_startable(), vec![1]);
        q.set_suspended(true);
        assert!(q.finish(1));
        // Slot free but suspended: the queued operation must not start.
        assert!(q.next_startable().is_empty());
        q.set_suspended(false);
        assert_eq!(q.next_startable(), vec![2]);
    }

    #[test]
    fn cancel_all_keeps_queued_work_until_the_next_scheduling_pass() {
        let mut q = queue_with(&[1, 2, 3]);
        q.set_max_concurrent(1);
        assert_eq!(q.next_startable(), vec![1]);
        q.cancel_all();
        // Documented: cancelling does not remove operations from the queue.
        assert_eq!(q.operation_count(), 3);
        // The queue reaches them, -start exits on the cancellation, they finish.
        assert!(q.next_startable().is_empty());
        assert_eq!(q.operation_ids(), vec![1]);
        assert!(q.finish(1));
        assert_eq!(q.operation_count(), 0);
    }

    #[test]
    fn cancelled_queue_keeps_counting_until_the_running_body_returns() {
        let mut q = queue_with(&[5]);
        assert_eq!(q.next_startable(), vec![5]);
        q.cancel_all();
        assert_eq!(q.operation_count(), 1, "running work is not dropped early");
        assert!(q.finish(5));
        assert_eq!(q.operation_count(), 0);
    }

    #[test]
    fn name_qos_and_underlying_queue_round_trip() {
        let mut q = Queue::default();
        assert_eq!(q.name(), None);
        assert_eq!(q.qos(), DEFAULT_QOS);
        assert_eq!(q.underlying(), 0);
        q.set_name(Some("com.example.work".into()));
        assert_eq!(q.name(), Some("com.example.work"));
        q.set_name(Some(String::new()));
        assert_eq!(q.name(), None, "an empty name clears it");
        q.set_name(Some("again".into()));
        q.set_qos(25);
        assert_eq!(q.qos(), 25);
        q.set_underlying(0x1234);
        assert_eq!(q.underlying(), 0x1234);
    }

    #[test]
    fn main_queue_is_a_singleton_serial_queue() {
        let mut reg = Registry::default();
        let mut next = 100;
        let mut alloc = || {
            next += 1;
            next
        };
        let first = reg.main_queue(&mut alloc);
        let second = reg.main_queue(&mut alloc);
        assert_eq!(first, second, "one main queue per process");
        assert_eq!(first, 101, "allocated once");
        assert!(reg.is_main(first));
        let main = reg.queue(first).expect("main queue state");
        assert_eq!(main.max_concurrent(), 1, "the main queue is serial");
        assert!(main.is_main_queue_serial());
        assert!(!reg.is_main(0));
        let other = reg.queue(999).expect("other queue");
        assert_eq!(other.max_concurrent(), DEFAULT_MAX_CONCURRENT);
        assert!(!reg.is_main(999));
        assert!(reg.queue(0).is_none());
        reg.clear();
        assert!(!reg.is_main(first));
    }

    #[test]
    fn missing_log_ranks_by_impact_and_dedupes() {
        let mut log = MissingLog::default();
        let line = log
            .record("addOperationWithBlock:", false, 0x10)
            .expect("first sighting logs");
        assert!(line.contains("ranked #1/1"), "{line}");
        assert!(line.contains("[sel] NSOperationQueue addOperationWithBlock:"));
        assert!(log.record("addOperationWithBlock:", false, 0x20).is_none());
        let line = log
            .record("addBarrierBlock:", true, 0x30)
            .expect("second distinct selector logs");
        // One main-thread caller weighs 5 against the first entry's 2.
        assert!(line.contains("ranked #1/2"), "{line}");
        assert_eq!(log.len(), 2);
        let ranked = log.ranked();
        assert_eq!(ranked[0].selector, "addBarrierBlock:");
        assert_eq!(ranked[0].main_thread_calls, 1);
        assert_eq!(ranked[1].calls, 2);
        assert_eq!(ranked[1].impact(), 2);
    }

    #[test]
    fn missing_log_bounds_its_growth() {
        let mut log = MissingLog::default();
        for i in 0..MAX_MISSING_ENTRIES {
            assert!(log.record(&format!("sel{i}:"), false, 0).is_some());
        }
        assert_eq!(log.len(), MAX_MISSING_ENTRIES);
        assert!(
            log.record("overflow:", false, 0).is_none(),
            "the log stops growing at its cap"
        );
        assert_eq!(log.len(), MAX_MISSING_ENTRIES);
    }
}
// ---- standalone-core-end ----

use super::foundation_nsblockoperation;
use super::*;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use wineglass_runtime::stubs::{GuestCallback, GuestCallbackResult};

const LOG_LIMIT: usize = 512;
static LOGS: AtomicUsize = AtomicUsize::new(0);

/// Always-on diagnostic for paths that silently do less than the guest asked.
fn log(message: &str) {
    if LOGS.fetch_add(1, Ordering::Relaxed) < LOG_LIMIT {
        eprintln!("[wineglass:foundation-nsoperationqueue] {message}");
    }
}

#[derive(Default)]
struct State {
    registry: Registry,
    missing: MissingLog,
}

fn state() -> &'static Mutex<State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(State::default()))
}

/// Selectors that belong to the generic NSObject surface and must keep falling
/// through to the shared dispatch instead of being reported as missing here.
fn is_object_surface(selector: &str) -> bool {
    matches!(
        selector,
        "retain"
            | "release"
            | "autorelease"
            | "retainCount"
            | "dealloc"
            | "class"
            | "self"
            | "zone"
            | "description"
            | "debugDescription"
            | "hash"
            | "copy"
            | "isEqual:"
            | "isKindOfClass:"
            | "isMemberOfClass:"
            | "respondsToSelector:"
            | "conformsToProtocol:"
            | "methodSignatureForSelector:"
            | "forwardingTargetForSelector:"
    )
}

fn note_missing(selector: &str, a: &StubArgs) -> StubOutcome {
    let line = state()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .missing
        .record(selector, a.on_main_thread, a.call_site);
    if let Some(line) = line {
        log(&line);
    }
    StubOutcome::Return(0)
}

/// One pending guest call in a queue drain.
struct Frame {
    addr: u64,
    args: [u64; 8],
}

/// Drives a queue's ready operations one guest call at a time, then retires the
/// operations whose bodies returned. The queue runs on the guest's single
/// cooperative thread, so a drain is synchronous: the guest calls happen inside
/// the `-addOperation:` / `-setSuspended:` message that made the work runnable,
/// and the final resume marks the operations finished.
struct Drain {
    queue: u64,
    frames: Mutex<VecDeque<Frame>>,
    finishing: Vec<u64>,
}

impl Drain {
    fn drive(self: &Arc<Self>) -> GuestCallbackResult {
        let frame = {
            let mut frames = self.frames.lock().unwrap_or_else(|e| e.into_inner());
            frames.pop_front()
        };
        match frame {
            None => {
                let mut guard = state().lock().unwrap_or_else(|p| p.into_inner());
                if let Some(q) = guard.registry.queue(self.queue) {
                    for id in &self.finishing {
                        q.finish(*id);
                    }
                }
                GuestCallbackResult::Return(0)
            }
            Some(frame) => {
                let me = Arc::clone(self);
                GuestCallbackResult::Call(GuestCallback::new(
                    frame.addr,
                    frame.args,
                    move |_ret, _mem| me.drive(),
                ))
            }
        }
    }
}

/// The guest calls that run one operation's body, or `None` when this layer
/// cannot execute it.
///
/// An `NSBlockOperation` this layer created runs its execution blocks (and any
/// due completion block) through their block invoke pointers, which is exactly
/// what its `-start` does. Any other operation is started by calling its own
/// guest `-start` implementation, so a guest `NSOperation` subclass runs its
/// real body.
fn operation_frames(g: &mut FrameworkState, id: u64, mem: &GuestMemory) -> Option<Vec<Frame>> {
    let class = g.objc.object_class(id)?.to_string();
    if class == "NSBlockOperation" && g.block_operations.get(id).is_some() {
        let items = g.block_operations.start_items(id);
        let mut frames = Vec::new();
        for block in items {
            match foundation_nsblockoperation::block_invoke(block, mem) {
                Some(invoke) => frames.push(Frame {
                    addr: invoke,
                    args: [block, 0, 0, 0, 0, 0, 0, 0],
                }),
                None => log(&format!(
                    "NSOperationQueue: block {block:#x} of operation {id:#x} has no readable invoke pointer; its body was not run"
                )),
            }
        }
        return Some(frames);
    }
    let imp = g.objc.lookup_guest_imp(&class, "start")?;
    Some(vec![Frame {
        addr: imp,
        args: [id, 0, 0, 0, 0, 0, 0, 0],
    }])
}

/// Start every operation the queue is ready for, invoking each one's body.
/// Suspension, the concurrency limit and cancellation are all decided by
/// [`Queue::next_startable`]; an operation with no runnable body is reported and
/// retired so no guest waits on it forever.
fn drain(
    g: &mut FrameworkState,
    queue: u64,
    selector: &str,
    a: &StubArgs,
    mem: &GuestMemory,
) -> StubOutcome {
    let started = {
        let mut guard = state().lock().unwrap_or_else(|p| p.into_inner());
        guard
            .registry
            .queue(queue)
            .map(Queue::next_startable)
            .unwrap_or_default()
    };
    if started.is_empty() {
        return StubOutcome::Return(0);
    }
    let mut frames = VecDeque::new();
    let mut running = Vec::new();
    let mut retired = Vec::new();
    for id in started {
        match operation_frames(g, id, mem) {
            Some(operation) if !operation.is_empty() => {
                frames.extend(operation);
                running.push(id);
            }
            Some(_) => {
                // Started, but the operation had nothing to run (a cancelled or
                // already finished body): it is finished.
                retired.push(id);
            }
            None => {
                let line = state()
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .missing
                    .record("operation-execution", a.on_main_thread, a.call_site);
                if let Some(line) = line {
                    log(&line);
                }
                log(&format!(
                    "NSOperationQueue [{selector}] operation {id:#x} has no runnable body; retired unexecuted"
                ));
                retired.push(id);
            }
        }
    }
    {
        let mut guard = state().lock().unwrap_or_else(|p| p.into_inner());
        if let Some(q) = guard.registry.queue(queue) {
            for id in &retired {
                q.finish(*id);
            }
        }
    }
    if frames.is_empty() {
        return StubOutcome::Return(0);
    }
    let drain = Arc::new(Drain {
        queue,
        frames: Mutex::new(frames),
        finishing: running,
    });
    match drain.drive() {
        GuestCallbackResult::Call(callback) => StubOutcome::GuestCallback(callback),
        GuestCallbackResult::Return(value) => StubOutcome::Return(value),
        GuestCallbackResult::Fail(_) => StubOutcome::Return(0),
    }
}

pub(super) fn class_message(
    g: &mut FrameworkState,
    class: &str,
    name: &str,
    _a: &StubArgs,
    _mem: &GuestMemory,
) -> Option<StubOutcome> {
    if class != "NSOperationQueue" {
        return None;
    }
    match name {
        "mainQueue" => {
            let id = {
                let mut st = state().lock().unwrap_or_else(|p| p.into_inner());
                st.registry
                    .main_queue(|| g.objc.alloc_object("NSOperationQueue"))
            };
            Some(StubOutcome::Return(id))
        }
        _ => None,
    }
}

pub(super) fn instance_message(
    g: &mut FrameworkState,
    receiver: u64,
    selector: &str,
    a: &StubArgs,
    mem: &GuestMemory,
) -> Option<StubOutcome> {
    if g.objc.object_class(receiver) != Some("NSOperationQueue") {
        return None;
    }
    match selector {
        "operationCount" => {
            let count = {
                let mut st = state().lock().unwrap_or_else(|p| p.into_inner());
                st.registry
                    .queue(receiver)
                    .map(|q| q.operation_count())
                    .unwrap_or(0)
            };
            Some(StubOutcome::Return(count as u64))
        }
        "operations" => {
            let ids = {
                let mut st = state().lock().unwrap_or_else(|p| p.into_inner());
                st.registry
                    .queue(receiver)
                    .map(|q| q.operation_ids())
                    .unwrap_or_default()
            };
            let array = g.objc.alloc_object("NSArray");
            g.arrays.insert(array, ids);
            Some(StubOutcome::Return(array))
        }
        "addOperation:" => {
            let operation = a.args[2];
            {
                let mut guard = state().lock().unwrap_or_else(|p| p.into_inner());
                if let Some(q) = guard.registry.queue(receiver) {
                    q.add(operation);
                }
            }
            Some(drain(g, receiver, "addOperation:", a, mem))
        }
        "addOperations:waitUntilFinished:" => {
            let array = a.args[2];
            let wait = a.args[3] != 0;
            let operations = g.arrays.get(&array).cloned().unwrap_or_default();
            {
                let mut guard = state().lock().unwrap_or_else(|p| p.into_inner());
                if let Some(q) = guard.registry.queue(receiver) {
                    for operation in operations {
                        q.add(operation);
                    }
                }
            }
            let outcome = drain(g, receiver, "addOperations:waitUntilFinished:", a, mem);
            if wait {
                let pending = {
                    let mut guard = state().lock().unwrap_or_else(|p| p.into_inner());
                    guard
                        .registry
                        .queue(receiver)
                        .map(|q| q.pending())
                        .unwrap_or(0)
                };
                if pending != 0 {
                    log(&format!(
                        "NSOperationQueue addOperations:waitUntilFinished:YES left {pending} operation(s) unrun (suspended or unrunnable); returned without blocking"
                    ));
                }
            }
            Some(outcome)
        }
        "cancelAllOperations" => {
            let mut st = state().lock().unwrap_or_else(|p| p.into_inner());
            if let Some(q) = st.registry.queue(receiver) {
                q.cancel_all();
            }
            Some(StubOutcome::Return(0))
        }
        "waitUntilAllOperationsAreFinished" => {
            let pending = {
                let mut st = state().lock().unwrap_or_else(|p| p.into_inner());
                st.registry
                    .queue(receiver)
                    .map(|q| q.pending())
                    .unwrap_or(0)
            };
            if pending != 0 {
                log(&format!(
                    "NSOperationQueue waitUntilAllOperationsAreFinished: {pending} operation(s) still queued and cannot run; returning without blocking"
                ));
            }
            Some(StubOutcome::Return(0))
        }
        "maxConcurrentOperationCount" => {
            let value = {
                let mut st = state().lock().unwrap_or_else(|p| p.into_inner());
                st.registry
                    .queue(receiver)
                    .map(|q| q.max_concurrent())
                    .unwrap_or(DEFAULT_MAX_CONCURRENT)
            };
            Some(StubOutcome::Return(value as u64))
        }
        "setMaxConcurrentOperationCount:" => {
            let value = a.args[2] as i64;
            let mut st = state().lock().unwrap_or_else(|p| p.into_inner());
            if st.registry.is_main(receiver) {
                log("NSOperationQueue setMaxConcurrentOperationCount: ignored on the main queue (documented: serial)");
                return Some(StubOutcome::Return(0));
            }
            if let Some(q) = st.registry.queue(receiver) {
                q.set_max_concurrent(value);
            }
            Some(StubOutcome::Return(0))
        }
        "isSuspended" => {
            let suspended = {
                let mut st = state().lock().unwrap_or_else(|p| p.into_inner());
                st.registry
                    .queue(receiver)
                    .map(|q| q.is_suspended())
                    .unwrap_or(false)
            };
            Some(StubOutcome::Return(u64::from(suspended)))
        }
        "setSuspended:" => {
            let suspended = a.args[2] != 0;
            {
                let mut st = state().lock().unwrap_or_else(|p| p.into_inner());
                if let Some(q) = st.registry.queue(receiver) {
                    q.set_suspended(suspended);
                }
            }
            if suspended {
                return Some(StubOutcome::Return(0));
            }
            // Resuming lets the queue reach its queued work.
            Some(drain(g, receiver, "setSuspended:", a, mem))
        }
        "qualityOfService" => {
            let qos = {
                let mut st = state().lock().unwrap_or_else(|p| p.into_inner());
                st.registry
                    .queue(receiver)
                    .map(|q| q.qos())
                    .unwrap_or(DEFAULT_QOS)
            };
            Some(StubOutcome::Return(qos as u64))
        }
        "setQualityOfService:" => {
            let qos = a.args[2] as i64;
            let mut st = state().lock().unwrap_or_else(|p| p.into_inner());
            if let Some(q) = st.registry.queue(receiver) {
                q.set_qos(qos);
            }
            Some(StubOutcome::Return(0))
        }
        "name" => {
            let name = {
                let mut st = state().lock().unwrap_or_else(|p| p.into_inner());
                st.registry
                    .queue(receiver)
                    .and_then(|q| q.name().map(str::to_owned))
            };
            Some(StubOutcome::Return(match name {
                Some(text) => g.ns_string(text),
                None => 0,
            }))
        }
        "setName:" => {
            let text = g
                .get_string(a.args[2])
                .filter(|text| text.len() <= 4096)
                .map(str::to_owned);
            let mut st = state().lock().unwrap_or_else(|p| p.into_inner());
            if let Some(q) = st.registry.queue(receiver) {
                q.set_name(text);
            }
            Some(StubOutcome::Return(0))
        }
        "underlyingQueue" => {
            let queue = {
                let mut st = state().lock().unwrap_or_else(|p| p.into_inner());
                st.registry
                    .queue(receiver)
                    .map(|q| q.underlying())
                    .unwrap_or(0)
            };
            Some(StubOutcome::Return(queue))
        }
        "setUnderlyingQueue:" => {
            let queue = a.args[2];
            let mut st = state().lock().unwrap_or_else(|p| p.into_inner());
            if let Some(q) = st.registry.queue(receiver) {
                q.set_underlying(queue);
            }
            Some(StubOutcome::Return(0))
        }
        other if is_object_surface(other) => None,
        other => Some(note_missing(other, a)),
    }
}

#[cfg(test)]
mod execution_tests {
    use super::*;
    use std::collections::HashMap;

    fn args(a: [u64; 8]) -> StubArgs<'static> {
        StubArgs {
            name: "objc_msgSend",
            args: a,
            fp: [0; 8],
            call_site: 0,
            guest_pc: 0,
            on_main_thread: true,
            sp: 0,
            all_regs: [0; 31],
            addr_names: Arc::new(HashMap::new()),
        }
    }

    fn send(
        g: &mut FrameworkState,
        recv: u64,
        sel: &str,
        a: [u64; 8],
        mem: &GuestMemory,
    ) -> Option<StubOutcome> {
        instance_message(g, recv, sel, &args(a), mem)
    }

    /// A queue object at a fixed address, so tests never share registry state
    /// through the object ids the runtime would otherwise hand out first.
    fn queue(g: &mut FrameworkState, at: u64) -> u64 {
        g.objc.alloc_object_at(at, "NSOperationQueue")
    }

    #[test]
    fn adding_a_guest_operation_calls_its_start() {
        let mut g = FrameworkState::new();
        let mem = GuestMemory::new();
        let q = queue(&mut g, 0x70_1000);
        let class = g
            .objc
            .register_class("TestGuestOperation", Some("NSObject"), vec![]);
        let sel = g.objc.intern_selector("start");
        g.objc.add_method(class, sel, 0x3000);
        let op = g.objc.alloc_object_at(0x70_2000, "TestGuestOperation");
        let out = send(&mut g, q, "addOperation:", [q, 0, op, 0, 0, 0, 0, 0], &mem);
        assert!(
            matches!(out, Some(StubOutcome::GuestCallback(_))),
            "the queue must start the operation by calling its guest -start, got {out:?}"
        );
    }

    #[test]
    fn adding_a_block_operation_invokes_its_block() {
        let mut g = FrameworkState::new();
        let mut mem = GuestMemory::new();
        let q = queue(&mut g, 0x71_1000);
        let op = g.objc.alloc_object_at(0x71_2000, "NSBlockOperation");
        g.block_operations.insert_with_block(op, 0x71_3000);
        // Block literal with a readable invoke pointer.
        mem.map_region(0x71_3000, 64);
        mem.write_u64(
            0x71_3000 + foundation_nsblockoperation::BLOCK_INVOKE_OFFSET,
            0x4000,
        )
        .unwrap();
        let out = send(&mut g, q, "addOperation:", [q, 0, op, 0, 0, 0, 0, 0], &mem);
        assert!(
            matches!(out, Some(StubOutcome::GuestCallback(_))),
            "a queued NSBlockOperation must run its block, got {out:?}"
        );
        assert!(
            g.block_operations.get(op).unwrap().is_finished(),
            "the queued operation's state machine ran"
        );
    }

    #[test]
    fn a_suspended_queue_runs_nothing_and_resuming_drains() {
        let mut g = FrameworkState::new();
        let mem = GuestMemory::new();
        let q = queue(&mut g, 0x72_1000);
        let class = g
            .objc
            .register_class("TestSuspendedOperation", Some("NSObject"), vec![]);
        let sel = g.objc.intern_selector("start");
        g.objc.add_method(class, sel, 0x3100);
        let op = g.objc.alloc_object_at(0x72_2000, "TestSuspendedOperation");
        assert_eq!(
            send(&mut g, q, "setSuspended:", [q, 0, 1, 0, 0, 0, 0, 0], &mem),
            Some(StubOutcome::Return(0))
        );
        assert_eq!(
            send(&mut g, q, "addOperation:", [q, 0, op, 0, 0, 0, 0, 0], &mem),
            Some(StubOutcome::Return(0)),
            "a suspended queue must not start work"
        );
        assert_eq!(
            send(&mut g, q, "operationCount", [q, 0, 0, 0, 0, 0, 0, 0], &mem),
            Some(StubOutcome::Return(1)),
            "the operation is still queued"
        );
        let out = send(&mut g, q, "setSuspended:", [q, 0, 0, 0, 0, 0, 0, 0], &mem);
        assert!(
            matches!(out, Some(StubOutcome::GuestCallback(_))),
            "resuming must drain the queued operation, got {out:?}"
        );
    }

    #[test]
    fn operation_without_a_runnable_body_is_reported_and_retired() {
        let mut g = FrameworkState::new();
        let mem = GuestMemory::new();
        let q = queue(&mut g, 0x73_1000);
        let op = g.objc.alloc_object_at(0x73_2000, "ForeignOperation");
        let out = send(&mut g, q, "addOperation:", [q, 0, op, 0, 0, 0, 0, 0], &mem);
        assert_eq!(
            out,
            Some(StubOutcome::Return(0)),
            "nothing can be called for an operation with no guest -start"
        );
        assert_eq!(
            send(&mut g, q, "operationCount", [q, 0, 0, 0, 0, 0, 0, 0], &mem),
            Some(StubOutcome::Return(0)),
            "no guest is left waiting on an operation this layer cannot run"
        );
    }
}
