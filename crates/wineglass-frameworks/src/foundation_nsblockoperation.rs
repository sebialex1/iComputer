//! `NSBlockOperation` — an `NSOperation` that runs one or more blocks as a
//! group, and reports the documented operation state machine.
//!
//! Documented behaviour implemented here:
//!
//! * A block operation finishes only after *all* of its execution blocks have
//!   finished (group semantics). Blocks are dispatched with default priority and
//!   may run concurrently, so their order is not defined; this implementation
//!   runs them in the order they were added, which is a legal schedule.
//! * `addExecutionBlock:` while the operation is executing or already finished
//!   throws `NSInvalidArgumentException`. This layer cannot raise, so the block
//!   is not added and a ranked missing-API line records the exception that
//!   Foundation would have raised.
//! * `start` does nothing when the operation is cancelled or already finished,
//!   does nothing while dependencies leave it not ready, and otherwise runs the
//!   blocks to completion.
//! * `cancel` sets `isCancelled`; an operation that is not executing moves
//!   straight to finished, and a finished or cancelled operation is still given
//!   its `completionBlock`.
//! * `completionBlock` runs when `isFinished` becomes true, after the main task.
//! * `isReady` is decided by dependencies: every dependency operation must have
//!   finished.
//! * `executionBlocks` returns the current blocks; `waitUntilFinished` returns
//!   immediately because `-start` is synchronous in this runtime.
//!
//! Guest block bodies cannot be invoked re-entrantly by this layer: a stub can
//! only tail-call one guest function. The core therefore takes a block runner
//! callback, and the adapter's runner reports the limitation through the ranked
//! missing-API log; the operation still reaches `finished` so no guest waits
//! forever. That runner seam is where a deferred guest-call queue plugs in.

// ---- standalone-core-begin ----
// Everything between the markers depends on nothing from the crate; a harness
// compiles this region on its own to run the unit tests below.

use std::collections::HashMap;

/// Bound on distinct selectors the missing-API log keeps.
pub const MAX_MISSING_ENTRIES: usize = 64;
/// `NSOperationQueuePriorityNormal`.
pub const DEFAULT_PRIORITY: i64 = 0;
/// `NSQualityOfServiceDefault`.
pub const DEFAULT_QOS: i64 = -1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum State {
    /// Created or initialised, not started yet.
    Ready,
    /// Inside `-start`, running blocks.
    Executing,
    /// Main task done, cancelled, or `-start` declined to run.
    Finished,
}

/// Why a block could not be added.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AddBlockError {
    /// nil block: nothing to add.
    Nil,
    /// `-addExecutionBlock:` after execution began or finished: Foundation
    /// raises `NSInvalidArgumentException`.
    AlreadyStarted,
}

/// What `-start` did, for the adapter and for tests.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StartReport {
    /// `false` when the documented checks sent `-start` home without work.
    pub started: bool,
    /// Blocks handed to the runner, in order.
    pub ran: Vec<u64>,
    /// Blocks the runner refused to run (guest bodies unavailable).
    pub unrun: Vec<u64>,
    /// Whether the completion block was handed to the runner.
    pub completion_ran: bool,
    /// `true` when `-start` found the operation already finished.
    pub already_finished: bool,
    /// `true` when dependencies blocked the start.
    pub not_ready: bool,
}

#[derive(Clone, Debug)]
pub struct BlockOperation {
    blocks: Vec<u64>,
    execution_order: Vec<u64>,
    completion: u64,
    /// The completion block became due (the operation reached finished) but no
    /// runner has offered it yet.
    completion_pending: bool,
    state: State,
    cancelled: bool,
    dependencies: Vec<u64>,
    name: Option<String>,
    priority: i64,
    qos: i64,
    /// Dependencies that were not operations this module knows about; they are
    /// treated as finished so a guest cannot be stranded on a subclass's work.
    unresolved_dependencies: u64,
}

impl Default for BlockOperation {
    fn default() -> Self {
        Self {
            blocks: Vec::new(),
            execution_order: Vec::new(),
            completion: 0,
            completion_pending: false,
            state: State::Ready,
            cancelled: false,
            dependencies: Vec::new(),
            name: None,
            priority: DEFAULT_PRIORITY,
            qos: DEFAULT_QOS,
            unresolved_dependencies: 0,
        }
    }
}

impl BlockOperation {
    /// `+blockOperationWithBlock:` — one block, ready, no completion block.
    pub fn with_block(block: u64) -> Self {
        let mut op = Self::default();
        if block != 0 {
            op.blocks.push(block);
        }
        op
    }

    pub fn state(&self) -> State {
        self.state
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled
    }

    pub fn is_finished(&self) -> bool {
        self.state == State::Finished
    }

    pub fn is_executing(&self) -> bool {
        self.state == State::Executing
    }

    /// `-addExecutionBlock:`. A nil block is ignored; adding after execution
    /// began is the documented exception case, reported as
    /// [`AddBlockError::AlreadyStarted`] and left unadded.
    pub fn add_execution_block(&mut self, block: u64) -> Result<(), AddBlockError> {
        if block == 0 {
            return Err(AddBlockError::Nil);
        }
        if self.state != State::Ready {
            return Err(AddBlockError::AlreadyStarted);
        }
        self.blocks.push(block);
        Ok(())
    }

    /// `-executionBlocks`: the blocks currently associated with the receiver.
    pub fn execution_blocks(&self) -> Vec<u64> {
        self.blocks.clone()
    }

    /// `-completionBlock` (0 means nil).
    pub fn completion_block(&self) -> u64 {
        self.completion
    }

    /// `-setCompletionBlock:`; nil clears it.
    pub fn set_completion_block(&mut self, block: u64) {
        self.completion = block;
        if block == 0 {
            self.completion_pending = false;
        }
    }

    /// `-cancel`. Cancelling a finished operation has no effect. An operation
    /// that is not executing moves to finished immediately, matching the
    /// documented behaviour for an operation that is not in a queue; its
    /// completion block becomes due and is offered at the next [`Self::start`]
    /// because this layer has no asynchronous completion pump.
    pub fn cancel(&mut self) -> bool {
        if self.state == State::Finished {
            return false;
        }
        self.cancelled = true;
        if self.state != State::Executing {
            self.state = State::Finished;
            self.completion_pending = self.completion != 0;
        }
        true
    }

    /// `-isReady`: ready once every dependency has finished.
    ///
    /// `dependencies` supplies one status per entry of [`Self::dependencies`],
    /// in the same order: `Some(true)` finished, `Some(false)` still pending,
    /// `None` an operation this layer has never seen. An unknown dependency is
    /// treated as finished (a guest must not be stranded forever on a subclass
    /// we cannot schedule) and counted in [`Self::unresolved_dependencies`] so
    /// the adapter can say so.
    pub fn is_ready(&mut self, dependencies: impl IntoIterator<Item = Option<bool>>) -> bool {
        let mut ready = true;
        self.unresolved_dependencies = 0;
        for status in dependencies {
            match status {
                Some(true) => {}
                Some(false) => ready = false,
                None => self.unresolved_dependencies += 1,
            }
        }
        ready
    }

    /// Dependencies that could not be resolved during the last [`Self::is_ready`].
    pub fn unresolved_dependencies(&self) -> u64 {
        self.unresolved_dependencies
    }

    /// True when a completion block is due but no runner has offered it yet.
    pub fn completion_pending(&self) -> bool {
        self.completion_pending
    }

    /// `-addDependency:`. A nil or duplicate dependency is ignored.
    pub fn add_dependency(&mut self, operation: u64) -> bool {
        if operation == 0 || self.dependencies.contains(&operation) {
            return false;
        }
        self.dependencies.push(operation);
        true
    }

    /// `-removeDependency:`.
    pub fn remove_dependency(&mut self, operation: u64) -> bool {
        let before = self.dependencies.len();
        self.dependencies.retain(|d| *d != operation);
        self.dependencies.len() != before
    }

    /// `-dependencies`.
    pub fn dependencies(&self) -> Vec<u64> {
        self.dependencies.clone()
    }

    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// `-setName:`; an empty name clears it, as with `NSOperation`.
    pub fn set_name(&mut self, name: Option<String>) {
        self.name = name.filter(|n| !n.is_empty());
    }

    pub fn queue_priority(&self) -> i64 {
        self.priority
    }

    pub fn set_queue_priority(&mut self, priority: i64) {
        self.priority = priority;
    }

    pub fn quality_of_service(&self) -> i64 {
        self.qos
    }

    pub fn set_quality_of_service(&mut self, qos: i64) {
        self.qos = qos;
    }

    /// Blocks handed to the runner by the last successful [`Self::start`].
    pub fn execution_order(&self) -> &[u64] {
        &self.execution_order
    }

    /// `-start`. `run(block)` returns `true` when the block body actually ran.
    ///
    /// Documented checks come first: a cancelled or already finished operation
    /// returns without running its blocks. Dependencies must be finished
    /// (`ready` decides, using [`Self::is_ready`]). Once the blocks have been
    /// offered to the runner the operation is finished, and a `completionBlock`
    /// is offered afterwards. A completion block that became due earlier — a
    /// cancellation outside a queue — is offered here too, so it is never lost.
    pub fn start(&mut self, ready: bool, mut run: impl FnMut(u64) -> bool) -> StartReport {
        let mut report = StartReport {
            started: false,
            ran: Vec::new(),
            unrun: Vec::new(),
            completion_ran: false,
            already_finished: false,
            not_ready: false,
        };
        if self.state == State::Finished {
            report.already_finished = true;
            if self.completion_pending {
                report.completion_ran = self.run_completion(&mut run);
            }
            return report;
        }
        if self.cancelled {
            // Documented: -start exits without running the task, and the
            // operation must end up finished.
            self.state = State::Finished;
            report.completion_ran = self.run_completion(&mut run);
            return report;
        }
        if !ready {
            report.not_ready = true;
            return report;
        }
        self.state = State::Executing;
        report.started = true;
        self.execution_order = self.blocks.clone();
        let blocks = self.blocks.clone();
        for block in blocks {
            if run(block) {
                report.ran.push(block);
            } else {
                report.unrun.push(block);
            }
        }
        self.state = State::Finished;
        report.completion_ran = self.run_completion(&mut run);
        report
    }

    fn run_completion(&mut self, run: &mut impl FnMut(u64) -> bool) -> bool {
        if self.completion == 0 {
            self.completion_pending = false;
            return false;
        }
        self.completion_pending = false;
        run(self.completion)
    }
}

/// Every block operation in the session.
#[derive(Debug, Clone, Default)]
pub struct Registry {
    operations: HashMap<u64, BlockOperation>,
}

impl Registry {
    /// State for `id`, created on first use so `alloc` + `init` works.
    pub fn operation(&mut self, id: u64) -> Option<&mut BlockOperation> {
        if id == 0 {
            return None;
        }
        Some(self.operations.entry(id).or_default())
    }

    /// `+blockOperationWithBlock:` bookkeeping.
    pub fn insert_with_block(&mut self, id: u64, block: u64) {
        if id == 0 {
            return;
        }
        self.operations
            .insert(id, BlockOperation::with_block(block));
    }

    pub fn get(&self, id: u64) -> Option<&BlockOperation> {
        self.operations.get(&id)
    }

    pub fn get_mut(&mut self, id: u64) -> Option<&mut BlockOperation> {
        self.operations.get_mut(&id)
    }

    /// Whether an operation is finished, or `None` when this module never saw it.
    pub fn finished(&self, id: u64) -> Option<bool> {
        self.operations.get(&id).map(BlockOperation::is_finished)
    }

    /// `-start` for `id` through the state machine: the returned ids are the
    /// blocks the guest must run, in order (execution blocks, then the
    /// completion block). A cancelled, not-ready already-finished or unknown
    /// operation yields only what the documented checks allow — nothing for a
    /// blocked start, just the completion block for a cancellation.
    pub fn start_items(&mut self, id: u64) -> Vec<u64> {
        let (ready, _unresolved) = self.is_ready(id);
        let Some(op) = self.operations.get_mut(&id) else {
            return Vec::new();
        };
        let mut items = Vec::new();
        op.start(ready, |block| {
            items.push(block);
            true
        });
        items
    }

    /// `-isReady` for `id`, resolving dependencies through this registry.
    /// Returns `(ready, unresolved_dependency_count)`.
    pub fn is_ready(&mut self, id: u64) -> (bool, u64) {
        let Some(dependencies) = self.operations.get(&id).map(BlockOperation::dependencies) else {
            return (true, 0);
        };
        let statuses: Vec<Option<bool>> = dependencies.iter().map(|d| self.finished(*d)).collect();
        let Some(op) = self.operations.get_mut(&id) else {
            return (true, 0);
        };
        let ready = op.is_ready(statuses);
        (ready, op.unresolved_dependencies())
    }

    pub fn len(&self) -> usize {
        self.operations.len()
    }

    pub fn is_empty(&self) -> bool {
        self.operations.is_empty()
    }

    pub fn clear(&mut self) {
        self.operations.clear();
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

/// Deduplicated, impact-ranked record of unsupported paths on this class.
#[derive(Debug, Clone, Default)]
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
            "missing API ranked #{rank}/{} [sel] NSBlockOperation {selector} calls={} impact={} main={} first_site={call_site:#x}",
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

/// What the dispatch layer needs from the framework to answer a message.
pub trait DispatchHost {
    /// Registered class name of an object handle.
    fn class_of(&self, object: u64) -> Option<String>;
    /// Value of an `NSString`-like object.
    fn text_value(&self, object: u64) -> Option<String>;
    /// Allocate an object of `class`.
    fn alloc_object(&mut self, class: &str) -> u64;
    /// Allocate an `NSArray` holding `items`.
    fn alloc_array(&mut self, items: Vec<u64>) -> u64;
    /// Allocate an `NSString` holding `text`.
    fn alloc_string(&mut self, text: &str) -> u64;
}

/// The guest blocks a `-start` must run, in order. Produced by the state
/// machine, so the adapter only has to turn block ids into guest calls.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StartPlan {
    /// Execution blocks in run order, followed by the completion block when it
    /// is due. Empty when the documented checks declined to run anything.
    pub items: Vec<u64>,
}

/// How the adapter should answer one guest message.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Reply {
    /// Not an `NSBlockOperation` message; the shared dispatch keeps going.
    NotHandled,
    /// Return this value (object id, BOOL or integer).
    Value(u64),
    /// Run these blocks now, through their guest invoke pointers, then return 0.
    Start(StartPlan),
    /// The call was recorded as missing; return 0.
    Missing,
}

/// Outcome of one dispatched message, plus any log lines to emit.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Handled {
    pub reply: Reply,
    pub log: Vec<String>,
}

impl Handled {
    fn value(value: u64) -> Self {
        Self {
            reply: Reply::Value(value),
            log: Vec::new(),
        }
    }

    fn not_handled() -> Self {
        Self {
            reply: Reply::NotHandled,
            log: Vec::new(),
        }
    }

    fn missing(missing: &mut MissingLog, selector: &str, on_main: bool, call_site: u64) -> Self {
        Self {
            reply: Reply::Missing,
            log: missing
                .record(selector, on_main, call_site)
                .into_iter()
                .collect(),
        }
    }
}

/// Dispatch a class-side message. `alloc`/`new` stay with the shared allocator.
pub fn class_message(
    registry: &mut Registry,
    missing: &mut MissingLog,
    host: &mut dyn DispatchHost,
    class: &str,
    selector: &str,
    args: &[u64; 8],
    on_main: bool,
    call_site: u64,
) -> Handled {
    if class != "NSBlockOperation" {
        return Handled::not_handled();
    }
    match selector {
        "alloc" | "new" => Handled::not_handled(),
        "blockOperationWithBlock:" => {
            let object = host.alloc_object("NSBlockOperation");
            registry.insert_with_block(object, args[2]);
            Handled::value(object)
        }
        _ => Handled::missing(missing, selector, on_main, call_site),
    }
}

/// Dispatch an instance-side message.
pub fn instance_message(
    registry: &mut Registry,
    missing: &mut MissingLog,
    host: &mut dyn DispatchHost,
    receiver: u64,
    selector: &str,
    args: &[u64; 8],
    on_main: bool,
    call_site: u64,
) -> Handled {
    if receiver == 0 || host.class_of(receiver).as_deref() != Some("NSBlockOperation") {
        return Handled::not_handled();
    }
    let mut log = Vec::new();
    let reply = match selector {
        "init" => {
            registry.operation(receiver);
            Reply::Value(receiver)
        }
        "addExecutionBlock:" => {
            let block = args[2];
            let Some(op) = registry.operation(receiver) else {
                return Handled::value(0);
            };
            match op.add_execution_block(block) {
                Ok(()) | Err(AddBlockError::Nil) => Reply::Value(0),
                Err(AddBlockError::AlreadyStarted) => {
                    // Foundation raises NSInvalidArgumentException here; this
                    // layer cannot, so say so and leave the block unadded.
                    if let Some(line) = missing.record(
                        "addExecutionBlock:(NSInvalidArgumentException)",
                        on_main,
                        call_site,
                    ) {
                        log.push(line);
                    }
                    log.push(
                        "NSBlockOperation addExecutionBlock: ignored; Foundation raises NSInvalidArgumentException after execution begins"
                            .to_string(),
                    );
                    Reply::Value(0)
                }
            }
        }
        "executionBlocks" => {
            let blocks = registry
                .operation(receiver)
                .map(|op| op.execution_blocks())
                .unwrap_or_default();
            Reply::Value(host.alloc_array(blocks))
        }
        "completionBlock" => Reply::Value(
            registry
                .operation(receiver)
                .map(|op| op.completion_block())
                .unwrap_or(0),
        ),
        "setCompletionBlock:" => {
            let block = args[2];
            if let Some(op) = registry.operation(receiver) {
                op.set_completion_block(block);
            }
            Reply::Value(0)
        }
        "start" | "main" => {
            // The state machine decides what may run: cancelled, blocked on a
            // dependency, or already finished operations yield nothing (or
            // just a pending completion block). Whatever it returns is what the
            // adapter must hand to the guest, in order.
            let items = registry.start_items(receiver);
            if let Some(op) = registry.get(receiver) {
                let unresolved = op.unresolved_dependencies();
                if unresolved != 0 {
                    log.push(format!(
                        "NSBlockOperation start: {unresolved} dependency operation(s) unknown to this layer treated as finished"
                    ));
                }
            }
            Reply::Start(StartPlan { items })
        }
        "cancel" => {
            if let Some(op) = registry.operation(receiver) {
                op.cancel();
            }
            Reply::Value(0)
        }
        "isFinished" => Reply::Value(u64::from(
            registry
                .operation(receiver)
                .is_some_and(|op| op.is_finished()),
        )),
        "isExecuting" => Reply::Value(u64::from(
            registry
                .operation(receiver)
                .is_some_and(|op| op.is_executing()),
        )),
        "isCancelled" => Reply::Value(u64::from(
            registry
                .operation(receiver)
                .is_some_and(|op| op.is_cancelled()),
        )),
        "isReady" => {
            let (ready, unresolved) = registry.is_ready(receiver);
            if unresolved != 0 {
                log.push(format!(
                    "NSBlockOperation isReady: {unresolved} dependency operation(s) unknown to this layer treated as finished"
                ));
            }
            Reply::Value(u64::from(ready))
        }
        "waitUntilFinished" => Reply::Value(0),
        "addDependency:" => {
            let dependency = args[2];
            if let Some(op) = registry.operation(receiver) {
                op.add_dependency(dependency);
            }
            Reply::Value(0)
        }
        "removeDependency:" => {
            let dependency = args[2];
            if let Some(op) = registry.operation(receiver) {
                op.remove_dependency(dependency);
            }
            Reply::Value(0)
        }
        "dependencies" => {
            let dependencies = registry
                .operation(receiver)
                .map(|op| op.dependencies())
                .unwrap_or_default();
            Reply::Value(host.alloc_array(dependencies))
        }
        "name" => {
            let name = registry
                .operation(receiver)
                .and_then(|op| op.name().map(str::to_owned));
            Reply::Value(name.map_or(0, |text| host.alloc_string(&text)))
        }
        "setName:" => {
            let object = args[2];
            let name = if object == 0 {
                None
            } else {
                host.text_value(object)
            };
            if let Some(op) = registry.operation(receiver) {
                op.set_name(name);
            }
            Reply::Value(0)
        }
        "queuePriority" => Reply::Value(
            registry
                .operation(receiver)
                .map(|op| op.queue_priority() as u64)
                .unwrap_or(DEFAULT_PRIORITY as u64),
        ),
        "setQueuePriority:" => {
            let priority = args[2] as i64;
            if let Some(op) = registry.operation(receiver) {
                op.set_queue_priority(priority);
            }
            Reply::Value(0)
        }
        "qualityOfService" => Reply::Value(
            registry
                .operation(receiver)
                .map(|op| op.quality_of_service() as u64)
                .unwrap_or(DEFAULT_QOS as u64),
        ),
        "setQualityOfService:" => {
            let qos = args[2] as i64;
            if let Some(op) = registry.operation(receiver) {
                op.set_quality_of_service(qos);
            }
            Reply::Value(0)
        }
        _ => {
            if let Some(line) = missing.record(selector, on_main, call_site) {
                log.push(line);
            }
            Reply::Missing
        }
    };
    Handled { reply, log }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct FakeHost {
        classes: HashMap<u64, String>,
        texts: HashMap<u64, String>,
        strings: Vec<String>,
        arrays: Vec<Vec<u64>>,
        next: u64,
    }

    impl FakeHost {
        fn new() -> Self {
            let mut host = Self {
                next: 0x900,
                ..Default::default()
            };
            host.classes.insert(0x700, "NSBlockOperation".into());
            host.classes.insert(0x701, "NSBlockOperation".into());
            host.classes.insert(0x800, "NSObject".into());
            host
        }
    }

    impl DispatchHost for FakeHost {
        fn class_of(&self, object: u64) -> Option<String> {
            self.classes.get(&object).cloned()
        }
        fn text_value(&self, object: u64) -> Option<String> {
            self.texts.get(&object).cloned()
        }
        fn alloc_object(&mut self, class: &str) -> u64 {
            self.next += 1;
            self.classes.insert(self.next, class.to_string());
            self.next
        }
        fn alloc_array(&mut self, items: Vec<u64>) -> u64 {
            self.arrays.push(items);
            self.alloc_object("NSArray")
        }
        fn alloc_string(&mut self, text: &str) -> u64 {
            self.strings.push(text.to_string());
            self.alloc_object("NSString")
        }
    }

    fn recording() -> (
        impl FnMut(u64) -> bool,
        std::rc::Rc<std::cell::RefCell<Vec<u64>>>,
    ) {
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let watcher = seen.clone();
        (
            move |block| {
                watcher.borrow_mut().push(block);
                true
            },
            seen,
        )
    }

    #[test]
    fn factory_and_block_list_round_trip() {
        let mut op = BlockOperation::with_block(11);
        assert_eq!(op.state(), State::Ready);
        assert_eq!(op.execution_blocks(), vec![11]);
        assert_eq!(op.completion_block(), 0);
        assert!(!op.is_finished());
        assert!(!op.is_executing());
        assert!(!op.is_cancelled());
        assert!(op.add_execution_block(12).is_ok());
        assert_eq!(op.execution_blocks(), vec![11, 12]);
        assert_eq!(op.add_execution_block(0), Err(AddBlockError::Nil));
        op.set_completion_block(90);
        assert_eq!(op.completion_block(), 90);
        op.set_completion_block(0);
        assert_eq!(op.completion_block(), 0, "nil clears the completion block");
    }

    #[test]
    fn start_runs_every_block_then_finishes_then_completion() {
        let mut op = BlockOperation::with_block(1);
        op.add_execution_block(2).unwrap();
        op.add_execution_block(3).unwrap();
        op.set_completion_block(99);
        let (run, seen) = recording();
        let report = op.start(true, run);
        assert!(report.started);
        assert_eq!(report.ran, vec![1, 2, 3]);
        assert!(report.unrun.is_empty());
        assert!(report.completion_ran);
        assert_eq!(*seen.borrow(), vec![1, 2, 3, 99], "completion runs last");
        assert_eq!(op.execution_order(), &[1, 2, 3]);
        assert_eq!(op.state(), State::Finished);
        assert!(op.is_finished());
        assert!(!op.is_executing());
        assert!(!op.completion_pending());

        // Starting a finished operation does not re-run anything.
        let (run, seen) = recording();
        let report = op.start(true, run);
        assert!(report.already_finished);
        assert!(!report.started);
        assert!(!report.completion_ran);
        assert!(seen.borrow().is_empty(), "no re-run, no second completion");
    }

    #[test]
    fn start_declines_when_not_ready_and_runs_nothing() {
        let mut op = BlockOperation::with_block(1);
        let (run, seen) = recording();
        let report = op.start(false, run);
        assert!(report.not_ready);
        assert!(!report.started);
        assert!(seen.borrow().is_empty());
        assert_eq!(
            op.state(),
            State::Ready,
            "a not-ready start leaves state alone"
        );
        assert!(!op.is_finished());
    }

    #[test]
    fn cancellation_before_start_finishes_and_defers_the_completion_block() {
        let mut op = BlockOperation::with_block(7);
        op.set_completion_block(8);
        assert!(op.cancel());
        assert!(op.is_cancelled());
        assert!(
            op.is_finished(),
            "an operation not in a queue finishes on cancel"
        );
        assert!(
            op.completion_pending(),
            "the completion block is still owed"
        );

        let (run, seen) = recording();
        let report = op.start(true, run);
        assert!(!report.started, "documented: -start exits on cancellation");
        assert!(
            report.completion_ran,
            "a cancelled operation still gets its completion block"
        );
        assert_eq!(*seen.borrow(), vec![8]);
        assert!(!op.completion_pending());

        // Cancelling again is a no-op.
        assert!(!op.cancel());
    }

    #[test]
    fn cancel_after_finish_has_no_effect() {
        let mut op = BlockOperation::with_block(1);
        let (run, _seen) = recording();
        op.start(true, run);
        assert!(op.is_finished());
        assert!(!op.cancel());
        assert!(
            !op.is_cancelled(),
            "cancelling a finished operation does nothing"
        );
    }

    #[test]
    fn adding_a_block_after_execution_begins_is_rejected() {
        let mut op = BlockOperation::with_block(1);
        let (run, _seen) = recording();
        op.start(true, run);
        assert_eq!(
            op.add_execution_block(2),
            Err(AddBlockError::AlreadyStarted),
            "documented exception case"
        );
        assert_eq!(op.execution_blocks(), vec![1]);
    }

    #[test]
    fn dependencies_drive_readiness_and_unresolved_ones_are_counted() {
        let mut op = BlockOperation::with_block(1);
        assert!(op.is_ready(std::iter::empty()));
        assert!(op.add_dependency(100));
        assert!(!op.add_dependency(100), "duplicate dependency ignored");
        assert!(!op.add_dependency(0), "nil dependency ignored");
        assert_eq!(op.dependencies(), vec![100]);

        assert!(!op.is_ready([Some(false)]));
        assert!(op.is_ready([Some(true)]));

        // An operation this layer never saw is treated as finished and counted.
        let mut op = BlockOperation::with_block(1);
        op.add_dependency(404);
        assert!(op.is_ready([None]));
        assert_eq!(op.unresolved_dependencies(), 1);

        assert!(op.remove_dependency(404));
        assert!(!op.remove_dependency(404));
        assert!(op.dependencies().is_empty());
    }

    #[test]
    fn registry_readiness_mixes_known_and_unknown_dependencies() {
        let mut registry = Registry::default();
        registry.insert_with_block(0x10, 1);
        registry.insert_with_block(0x20, 2);
        registry.get_mut(0x10).unwrap().add_dependency(0x20);
        registry.get_mut(0x10).unwrap().add_dependency(0x99);

        let (ready, unresolved) = registry.is_ready(0x10);
        assert!(!ready, "0x20 has not finished");
        assert_eq!(unresolved, 1, "0x99 is unknown and assumed finished");

        let (run, _seen) = recording();
        registry.get_mut(0x20).unwrap().start(true, run);
        let (ready, unresolved) = registry.is_ready(0x10);
        assert!(ready);
        assert_eq!(unresolved, 1);
        // Readiness of an operation the registry never saw defaults to ready.
        assert_eq!(registry.is_ready(0x1234), (true, 0));
    }

    #[test]
    fn name_priority_and_qos_round_trip() {
        let mut op = BlockOperation::default();
        assert_eq!(op.name(), None);
        assert_eq!(op.queue_priority(), DEFAULT_PRIORITY);
        assert_eq!(op.quality_of_service(), DEFAULT_QOS);
        op.set_name(Some("com.example.op".into()));
        assert_eq!(op.name(), Some("com.example.op"));
        op.set_name(Some(String::new()));
        assert_eq!(op.name(), None, "an empty name clears it");
        op.set_queue_priority(4);
        assert_eq!(op.queue_priority(), 4);
        op.set_quality_of_service(25);
        assert_eq!(op.quality_of_service(), 25);
    }

    #[test]
    fn unrun_blocks_are_reported_without_losing_the_finished_state() {
        let mut op = BlockOperation::with_block(1);
        op.add_execution_block(2).unwrap();
        let report = op.start(true, |_| false);
        assert!(report.started);
        assert!(report.ran.is_empty());
        assert_eq!(report.unrun, vec![1, 2]);
        assert!(
            op.is_finished(),
            "an operation whose bodies cannot run still finishes, so no guest hangs"
        );
    }

    #[test]
    fn class_dispatch_builds_operations_and_reports_missing_selectors() {
        let mut registry = Registry::default();
        let mut missing = MissingLog::default();
        let mut host = FakeHost::new();
        let mut args = [0u64; 8];
        args[2] = 42;
        let handled = class_message(
            &mut registry,
            &mut missing,
            &mut host,
            "NSBlockOperation",
            "blockOperationWithBlock:",
            &args,
            false,
            0x10,
        );
        let object = match handled.reply {
            Reply::Value(id) => id,
            other => panic!("expected an object, got {other:?}"),
        };
        assert!(handled.log.is_empty());
        assert_eq!(
            registry.get(object).map(BlockOperation::execution_blocks),
            Some(vec![42])
        );

        // alloc/new belong to the generic allocator.
        for selector in ["alloc", "new"] {
            let handled = class_message(
                &mut registry,
                &mut missing,
                &mut host,
                "NSBlockOperation",
                selector,
                &[0; 8],
                false,
                0,
            );
            assert_eq!(handled.reply, Reply::NotHandled);
        }
        // Another class is not ours.
        let handled = class_message(
            &mut registry,
            &mut missing,
            &mut host,
            "NSOperation",
            "blockOperationWithBlock:",
            &args,
            false,
            0,
        );
        assert_eq!(handled.reply, Reply::NotHandled);

        // Unknown class selector: ranked missing line.
        let handled = class_message(
            &mut registry,
            &mut missing,
            &mut host,
            "NSBlockOperation",
            "blockOperationWithNothing",
            &[0; 8],
            false,
            0x20,
        );
        assert_eq!(handled.reply, Reply::Missing);
        assert!(
            handled.log[0].contains("ranked #1/1 [sel] NSBlockOperation blockOperationWithNothing")
        );
    }

    fn send(
        registry: &mut Registry,
        missing: &mut MissingLog,
        host: &mut FakeHost,
        selector: &str,
        arg: u64,
    ) -> Handled {
        let mut args = [0u64; 8];
        args[2] = arg;
        instance_message(registry, missing, host, 0x700, selector, &args, false, 0x30)
    }

    #[test]
    fn instance_dispatch_covers_the_state_surface() {
        let mut registry = Registry::default();
        registry.insert_with_block(0x700, 11);
        let mut missing = MissingLog::default();
        let mut host = FakeHost::new();

        assert_eq!(
            send(&mut registry, &mut missing, &mut host, "isFinished", 0).reply,
            Reply::Value(0)
        );
        assert_eq!(
            send(&mut registry, &mut missing, &mut host, "isExecuting", 0).reply,
            Reply::Value(0)
        );
        assert_eq!(
            send(&mut registry, &mut missing, &mut host, "isCancelled", 0).reply,
            Reply::Value(0)
        );
        assert_eq!(
            send(&mut registry, &mut missing, &mut host, "isReady", 0).reply,
            Reply::Value(1)
        );
        assert_eq!(
            send(
                &mut registry,
                &mut missing,
                &mut host,
                "waitUntilFinished",
                0
            )
            .reply,
            Reply::Value(0)
        );
        assert_eq!(
            send(&mut registry, &mut missing, &mut host, "queuePriority", 0).reply,
            Reply::Value(0)
        );
        assert_eq!(
            send(
                &mut registry,
                &mut missing,
                &mut host,
                "qualityOfService",
                0
            )
            .reply,
            Reply::Value(u64::MAX)
        );
        assert_eq!(
            send(&mut registry, &mut missing, &mut host, "completionBlock", 0).reply,
            Reply::Value(0)
        );

        assert_eq!(
            send(
                &mut registry,
                &mut missing,
                &mut host,
                "addExecutionBlock:",
                12
            )
            .reply,
            Reply::Value(0)
        );
        assert_eq!(
            registry.get(0x700).unwrap().execution_blocks(),
            vec![11, 12]
        );
        assert_eq!(
            send(
                &mut registry,
                &mut missing,
                &mut host,
                "setCompletionBlock:",
                77
            )
            .reply,
            Reply::Value(0)
        );
        assert_eq!(
            send(&mut registry, &mut missing, &mut host, "completionBlock", 0).reply,
            Reply::Value(77)
        );

        assert_eq!(
            send(&mut registry, &mut missing, &mut host, "start", 0).reply,
            Reply::Start(StartPlan {
                items: vec![11, 12, 77]
            }),
            "dispatch reports the blocks the guest must run: execution blocks then the completion block"
        );
        // The state machine advanced during dispatch: the adapter only has to
        // issue the guest calls for the reported blocks.
        assert_eq!(
            send(&mut registry, &mut missing, &mut host, "isFinished", 0).reply,
            Reply::Value(1)
        );
        assert!(missing.is_empty(), "supported selectors never log");
    }

    #[test]
    fn instance_dispatch_rejects_foreign_receivers_and_logs_unknowns() {
        let mut registry = Registry::default();
        registry.insert_with_block(0x700, 11);
        let mut missing = MissingLog::default();
        let mut host = FakeHost::new();

        let handled = instance_message(
            &mut registry,
            &mut missing,
            &mut host,
            0x800,
            "isFinished",
            &[0; 8],
            false,
            0,
        );
        assert_eq!(handled.reply, Reply::NotHandled);
        assert!(handled.log.is_empty());

        let handled = instance_message(
            &mut registry,
            &mut missing,
            &mut host,
            0,
            "isFinished",
            &[0; 8],
            false,
            0,
        );
        assert_eq!(handled.reply, Reply::NotHandled);

        let handled = send(&mut registry, &mut missing, &mut host, "main", 0);
        assert_eq!(
            handled.reply,
            Reply::Start(StartPlan { items: vec![11] }),
            "-main runs the operation body, like -start"
        );
    }

    #[test]
    fn adding_a_block_after_start_logs_the_documented_exception() {
        let mut registry = Registry::default();
        registry.insert_with_block(0x700, 11);
        let mut missing = MissingLog::default();
        let mut host = FakeHost::new();

        let (run, _seen) = recording();
        registry.get_mut(0x700).unwrap().start(true, run);
        let handled = send(
            &mut registry,
            &mut missing,
            &mut host,
            "addExecutionBlock:",
            13,
        );
        assert_eq!(handled.reply, Reply::Value(0));
        assert_eq!(
            registry.get(0x700).unwrap().execution_blocks(),
            vec![11],
            "the late block is not added"
        );
        assert!(handled.log[0].contains("addExecutionBlock:(NSInvalidArgumentException)"));
        assert!(handled.log[1].contains("Foundation raises NSInvalidArgumentException"));
        assert_eq!(missing.len(), 1);
    }

    #[test]
    fn arrays_and_strings_are_published_for_collection_surface() {
        let mut registry = Registry::default();
        registry.insert_with_block(0x700, 11);
        assert!(registry.get_mut(0x700).unwrap().add_dependency(0x701));
        registry
            .get_mut(0x700)
            .unwrap()
            .set_name(Some("worker".into()));
        let mut missing = MissingLog::default();
        let mut host = FakeHost::new();

        assert_eq!(
            send(&mut registry, &mut missing, &mut host, "executionBlocks", 0).reply,
            Reply::Value(0x901)
        );
        assert_eq!(
            send(&mut registry, &mut missing, &mut host, "dependencies", 0).reply,
            Reply::Value(0x902)
        );
        assert_eq!(
            send(&mut registry, &mut missing, &mut host, "name", 0).reply,
            Reply::Value(0x903)
        );
        assert_eq!(host.arrays, vec![vec![11], vec![0x701]]);
        assert_eq!(host.strings, vec!["worker".to_string()]);
    }

    #[test]
    fn set_name_reads_the_string_or_clears_on_nil() {
        let mut registry = Registry::default();
        registry.insert_with_block(0x700, 11);
        let mut missing = MissingLog::default();
        let mut host = FakeHost::new();
        host.texts.insert(0x500, "job".into());

        assert_eq!(
            send(&mut registry, &mut missing, &mut host, "setName:", 0x500).reply,
            Reply::Value(0)
        );
        assert_eq!(registry.get(0x700).unwrap().name(), Some("job"));
        assert_eq!(
            send(&mut registry, &mut missing, &mut host, "setName:", 0).reply,
            Reply::Value(0)
        );
        assert_eq!(registry.get(0x700).unwrap().name(), None);
    }

    /// Independent model of the documented main-task rules, written from the
    /// documentation rather than from the implementation: blocks are added only
    /// while the operation has not run, `-start` runs every block once when the
    /// operation is ready, a cancelled operation finishes without running, and a
    /// finished operation never runs again.
    struct Model {
        blocks: Vec<u64>,
        finished: bool,
        executing: bool,
        cancelled: bool,
        runs: Vec<u64>,
    }

    impl Model {
        fn new() -> Self {
            Self {
                blocks: Vec::new(),
                finished: false,
                executing: false,
                cancelled: false,
                runs: Vec::new(),
            }
        }

        fn add(&mut self, block: u64) -> bool {
            if block == 0 || self.finished || self.executing {
                return false;
            }
            self.blocks.push(block);
            true
        }

        fn start(&mut self) {
            if self.finished || self.cancelled {
                self.finished = true;
                return;
            }
            self.executing = true;
            self.runs.extend(self.blocks.iter().copied());
            self.executing = false;
            self.finished = true;
        }

        fn cancel(&mut self) {
            if self.finished {
                return;
            }
            self.cancelled = true;
            if !self.executing {
                self.finished = true;
            }
        }
    }

    #[test]
    fn state_machine_matches_an_independent_model() {
        let mut seed: u64 = 0x5eed_2026_0b10_0c4e;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut op = BlockOperation::default();
        let mut model = Model::new();
        let mut compared = 0u32;
        for step in 0..500u32 {
            match next() % 4 {
                0 => {
                    let block = next() % 7 + 1;
                    let added = op.add_execution_block(block).is_ok();
                    assert_eq!(added, model.add(block), "add at step {step}");
                }
                1 => {
                    let (run, seen) = recording();
                    let report = op.start(true, run);
                    model.start();
                    assert_eq!(report.ran, model.runs, "runs at step {step}");
                    assert_eq!(*seen.borrow(), model.runs, "offered at step {step}");
                    assert_eq!(report.started, !model.cancelled, "started at step {step}");
                }
                2 => {
                    let changed = op.cancel();
                    let was_finished = model.finished;
                    model.cancel();
                    assert_eq!(changed, !was_finished, "cancel result at step {step}");
                }
                _ => {}
            }
            assert_eq!(op.execution_blocks(), model.blocks, "blocks at step {step}");
            assert_eq!(op.is_finished(), model.finished, "finished at step {step}");
            assert_eq!(
                op.is_cancelled(),
                model.cancelled,
                "cancelled at step {step}"
            );
            compared += 3;
        }
        assert_eq!(compared, 1500);
        assert!(model.finished, "the runs exercise the finished path");
        assert!(model.cancelled, "the runs exercise the cancelled path");
    }

    #[test]
    fn missing_log_ranks_by_impact_and_bounds_growth() {
        let mut log = MissingLog::default();
        let line = log
            .record("main", false, 0x10)
            .expect("first sighting logs");
        assert!(line.contains("ranked #1/1"), "{line}");
        assert!(log.record("main", false, 0x20).is_none());
        let line = log
            .record("startAndReturnError:", true, 0x30)
            .expect("second distinct selector logs");
        // One main-thread caller weighs 5 against the first entry's 2.
        assert!(line.contains("ranked #1/2"), "{line}");
        assert_eq!(log.len(), 2);
        for i in 0..MAX_MISSING_ENTRIES {
            log.record(&format!("filler{i}"), false, 0);
        }
        assert_eq!(log.len(), MAX_MISSING_ENTRIES, "the log stops growing");
        assert!(log.record("overflow", false, 0).is_none());
    }
}
// ---- standalone-core-end ----

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use wineglass_runtime::stubs::{GuestCallback, GuestCallbackResult, StubOutcome};
use wineglass_runtime::GuestMemory;

/// Offset of the `invoke` field inside a Clang block literal
/// (`struct Block_layout`: isa, flags, reserved, invoke). The same layout the
/// `UIAction` handler and `AVAudioSession` permission paths use.
pub(super) const BLOCK_INVOKE_OFFSET: u64 = 24;

const LOG_LIMIT: usize = 256;
static LOGS: AtomicUsize = AtomicUsize::new(0);

/// Always-on diagnostic for a block this layer could not call.
fn log(message: &str) {
    if LOGS.fetch_add(1, Ordering::Relaxed) < LOG_LIMIT {
        eprintln!("[wineglass:foundation-nsblockoperation] {message}");
    }
}

/// `invoke` pointer of a guest block, or `None` when the pointer or its block
/// header cannot be read. A Swift thunk or a block whose header is not mapped
/// cannot be called and is reported instead of being run as a made-up address.
pub(super) fn block_invoke(block: u64, mem: &GuestMemory) -> Option<u64> {
    if block == 0 {
        return None;
    }
    mem.read_u64(block.wrapping_add(BLOCK_INVOKE_OFFSET))
        .ok()
        .filter(|invoke| *invoke != 0)
}

/// One pending guest block call in a `-start` chain.
struct Frame {
    invoke: u64,
    block: u64,
}

/// Drives the ordered execution of one operation's blocks: every frame is
/// tail-called with the block as the only argument (`void (^)(void)`), and the
/// next frame starts when the previous body returns. The state machine has
/// already advanced to finished before the chain starts, because a stub cannot
/// resume after the last guest call.
struct Run {
    frames: Mutex<VecDeque<Frame>>,
}

impl Run {
    fn drive(self: &Arc<Self>) -> GuestCallbackResult {
        let frame = {
            let mut frames = self.frames.lock().unwrap_or_else(|e| e.into_inner());
            frames.pop_front()
        };
        match frame {
            None => GuestCallbackResult::Return(0),
            Some(frame) => {
                let me = Arc::clone(self);
                GuestCallbackResult::Call(GuestCallback::new(
                    frame.invoke,
                    [frame.block, 0, 0, 0, 0, 0, 0, 0],
                    move |_ret, _mem| me.drive(),
                ))
            }
        }
    }
}

/// Turn a `-start` plan into real guest calls. Blocks whose `invoke` pointer
/// cannot be read are reported and skipped; `-start` returns void, so the
/// final result is 0.
pub fn run_plan(plan: StartPlan, mem: &GuestMemory) -> StubOutcome {
    let mut frames = VecDeque::new();
    for block in plan.items {
        match block_invoke(block, mem) {
            Some(invoke) => frames.push_back(Frame { invoke, block }),
            None => log(&format!(
                "start: block {block:#x} has no readable invoke pointer; its body was not run"
            )),
        }
    }
    if frames.is_empty() {
        return StubOutcome::Return(0);
    }
    let run = Arc::new(Run {
        frames: Mutex::new(frames),
    });
    match run.drive() {
        GuestCallbackResult::Call(callback) => StubOutcome::GuestCallback(callback),
        GuestCallbackResult::Return(value) => StubOutcome::Return(value),
        GuestCallbackResult::Fail(_) => StubOutcome::Return(0),
    }
}

#[cfg(test)]
mod invocation_tests {
    use super::*;

    fn block_at(mem: &mut GuestMemory, base: u64, invoke: u64) {
        mem.map_region(base, 64);
        mem.write_u64(base + BLOCK_INVOKE_OFFSET, invoke).unwrap();
    }

    #[test]
    fn start_plan_becomes_a_guest_call_chain() {
        let mut mem = GuestMemory::new();
        block_at(&mut mem, 0x1000, 0x2000);
        block_at(&mut mem, 0x1100, 0x2100);
        let plan = StartPlan {
            items: vec![0x1000, 0x1100],
        };
        assert!(
            matches!(run_plan(plan, &mem), StubOutcome::GuestCallback(_)),
            "a readable block must be invoked through its invoke pointer"
        );
    }

    #[test]
    fn unreadable_block_is_skipped_and_start_returns_void() {
        let mem = GuestMemory::new();
        let plan = StartPlan {
            items: vec![0x1000],
        };
        assert_eq!(
            run_plan(plan, &mem),
            StubOutcome::Return(0),
            "a block whose header is unmapped cannot be called"
        );
    }

    #[test]
    fn empty_plan_calls_nothing() {
        let mem = GuestMemory::new();
        assert_eq!(run_plan(StartPlan::default(), &mem), StubOutcome::Return(0));
    }

    #[test]
    fn slash_main_and_start_share_the_execution_path() {
        let mut registry = Registry::default();
        registry.insert_with_block(0x700, 11);
        let items = registry.start_items(0x700);
        assert_eq!(items, vec![11]);
        assert!(registry.get(0x700).unwrap().is_finished());
    }

    #[test]
    fn cancelled_operation_reports_only_its_completion_block() {
        let mut registry = Registry::default();
        registry.insert_with_block(0x700, 11);
        let op = registry.get_mut(0x700).unwrap();
        op.set_completion_block(99);
        op.cancel();
        assert_eq!(
            registry.start_items(0x700),
            vec![99],
            "-start on a cancelled operation runs no execution block but still delivers the completion block"
        );
    }
}
