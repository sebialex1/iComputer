//! `NSMachPort` / `NSPort` semantics for guest games.
//!
//! Guest games use `NSMachPort` mostly for identity and lifecycle bookkeeping:
//! a port object they create, keep valid, hand a delegate to, schedule in a run
//! loop, and eventually invalidate. The Mach IPC underneath it does not exist
//! on this host, so this module implements exactly the documented object
//! contract and refuses to fake the transport.
//!
//! Covered call set (public Apple documentation semantics only):
//!   class:    port, portWithMachPort:, portWithMachPort:options:
//!   instance: init, initWithMachPort:, initWithMachPort:options:, machPort,
//!             isValid, invalidate, delegate, setDelegate:,
//!             scheduleInRunLoop:forMode:, removeFromRunLoop:forMode:
//!
//! Documented behaviour that is honoured: `NSPort` is abstract and
//! `+[NSPort port]` yields an `NSMachPort`; `-invalidate` marks the receiver
//! invalid and `-isValid` then answers NO; `+portWithMachPort:options:` and
//! `-initWithMachPort:options:` take the documented
//! `NSMachPortDeallocateNone` / `…SendRight` / `…ReceiveRight` mask; the
//! delegate is stored without being retained.
//!
//! Behaviour we cannot honour is never faked. Creating a port without an
//! explicit Mach port needs a host Mach port allocation, invalidation cannot
//! post `NSPortDidBecomeInvalidNotification` through this layer, scheduling
//! cannot create a real run-loop source (no message can ever arrive), and the
//! `…Deallocate*Right` options have no Mach right to release. Each of those
//! logs one ranked missing-API line and returns the documented safe default.
//! Message delivery itself (`NSPortMessage`, delegate callbacks) is not
//! implemented at all; guests that reach for it fall through to the runtime's
//! usual unknown-selector accounting.
//!
//! The `Ports` model below is dependency-free (std only) so its tests run
//! against the exact semantics the dispatch layer uses; `wg_core_only` is set
//! only by that standalone harness.
//!
//! Sources: <https://developer.apple.com/documentation/foundation/port>,
//! <https://developer.apple.com/documentation/foundation/nsmachport>,
//! <https://developer.apple.com/documentation/foundation/nsmachport/options>,
//! and the Foundation release notes for the option flags.

#![allow(unexpected_cfgs)]

// Mirrors every `foundation_*` module: crate-root items (FrameworkState,
// StubOutcome, …) arrive through the parent glob so the dispatch glue below can
// name them as `super::…`. Gated out of the standalone core harness.
#[cfg(not(wg_core_only))]
use super::*;

use std::collections::{BTreeMap, HashMap};

/// `mach_port_t` value meaning "no port right": `MACH_PORT_NULL` is 0.
pub(super) const MACH_PORT_NULL: u32 = 0;
/// `NSMachPortDeallocateSendRight` (`1 << 0`).
pub(super) const DEALLOCATE_SEND_RIGHT: u64 = 1 << 0;
/// `NSMachPortDeallocateReceiveRight` (`1 << 1`).
pub(super) const DEALLOCATE_RECEIVE_RIGHT: u64 = 1 << 1;
/// Only these two bits are defined; other bits in the `NSUInteger` options
/// argument carry no documented meaning and are dropped.
pub(super) const OPTIONS_MASK: u64 = DEALLOCATE_SEND_RIGHT | DEALLOCATE_RECEIVE_RIGHT;
/// Identity/bounds guard: never model unbounded port objects.
const MAX_PORTS: usize = 256;
/// A port scheduled in more modes than this is not a real pattern; the list is
/// bookkeeping only.
const MAX_SCHEDULES: usize = 8;

/// One modelled `NSMachPort` object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Port {
    /// The Mach port name the guest supplied, or `MACH_PORT_NULL` when the
    /// object was created without one (we cannot allocate a real one).
    pub mach_port: u32,
    /// Masked `NSMachPort.Options` this object was created with.
    pub options: u64,
    /// `-isValid`: YES until `-invalidate`.
    pub valid: bool,
    /// `-delegate`: object id, 0 for nil. Not retained, matching Apple's
    /// non-owning delegate relationship.
    pub delegate: u64,
    /// `(run loop object, mode object)` pairs from
    /// `-scheduleInRunLoop:forMode:`, in scheduling order.
    pub schedules: Vec<(u64, u64)>,
}

impl Port {
    fn new(mach_port: u32, options: u64) -> Self {
        Self {
            mach_port,
            options: options & OPTIONS_MASK,
            valid: true,
            delegate: 0,
            schedules: Vec::new(),
        }
    }
}

/// Why an `NSPort` entry point cannot be honoured here, and what it does
/// instead. Weights drive the ranked missing-API line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Unsupported {
    /// A port created without an explicit Mach port needs the host to allocate
    /// one; this runtime has no Mach IPC, so the object carries
    /// `MACH_PORT_NULL`.
    MachPortAllocation = 4,
    /// Scheduling cannot create a run-loop source: no Mach message can ever
    /// arrive, so the port would never fire.
    RunLoopSource = 3,
    /// `-invalidate` cannot post `NSPortDidBecomeInvalidNotification` through
    /// this layer; the object is marked invalid regardless.
    InvalidNotification = 2,
    /// `NSMachPortDeallocate{Send,Receive}Right` has no Mach right to release.
    RightsDeallocation = 1,
}

impl Unsupported {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::MachPortAllocation => "mach-port-allocation-unavailable",
            Self::RunLoopSource => "run-loop-source-unavailable",
            Self::InvalidNotification => "port-invalid-notification-undelivered",
            Self::RightsDeallocation => "mach-port-rights-not-deallocated",
        }
    }

    fn weight(self) -> u64 {
        self as u64
    }
}

#[derive(Debug, Default, Clone)]
struct MissingEntry {
    calls: u64,
}

/// One ranked missing-API record, ready to log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct MissingNote {
    pub rank: usize,
    pub impact: u64,
    pub calls: u64,
    pub reason: &'static str,
}

/// Per-session `NSMachPort` model. `Default` is what `FrameworkState::new`
/// needs; object ids arrive from the ObjC runtime through the `alloc` closure.
#[derive(Debug, Clone, Default)]
pub(super) struct Ports {
    ports: HashMap<u64, Port>,
    missing: BTreeMap<u8, MissingEntry>,
}

impl Ports {
    pub(super) fn is_port(&self, object: u64) -> bool {
        self.ports.contains_key(&object)
    }

    pub(super) fn port(&self, object: u64) -> Option<&Port> {
        self.ports.get(&object)
    }

    pub(super) fn port_mut(&mut self, object: u64) -> Option<&mut Port> {
        self.ports.get_mut(&object)
    }

    pub(super) fn len(&self) -> usize {
        self.ports.len()
    }

    /// `+port`, `+portWithMachPort:`, `+portWithMachPort:options:`. `None`
    /// means "no explicit Mach port was supplied", which needs an allocation we
    /// cannot perform. Returns the new object id, or `None` at the model cap.
    pub(super) fn create(
        &mut self,
        mach_port: Option<u32>,
        options: u64,
        mut alloc: impl FnMut() -> u64,
    ) -> Option<u64> {
        if self.ports.len() >= MAX_PORTS {
            return None;
        }
        let mach_port = self.resolve_mach_port(mach_port, options);
        let object = alloc();
        self.ports.insert(object, Port::new(mach_port, options));
        Some(object)
    }

    /// `-init`, `-initWithMachPort:`, `-initWithMachPort:options:` on an object
    /// the runtime already allocated.
    pub(super) fn adopt(&mut self, object: u64, mach_port: Option<u32>, options: u64) -> bool {
        if object == 0 || self.ports.len() >= MAX_PORTS {
            return false;
        }
        let mach_port = self.resolve_mach_port(mach_port, options);
        self.ports.insert(object, Port::new(mach_port, options));
        true
    }

    /// `-machPort`. `None` when the object is not a modelled port.
    pub(super) fn mach_port(&self, object: u64) -> Option<u32> {
        self.port(object).map(|port| port.mach_port)
    }

    /// `-isValid`. `None` when the object is not a modelled port.
    pub(super) fn is_valid(&self, object: u64) -> Option<bool> {
        self.port(object).map(|port| port.valid)
    }

    /// `-invalidate`. Marks the receiver invalid (idempotent) and records that
    /// the documented `NSPortDidBecomeInvalidNotification` could not be posted.
    pub(super) fn invalidate(&mut self, object: u64) -> bool {
        let Some(port) = self.ports.get_mut(&object) else {
            return false;
        };
        if !port.valid {
            return true;
        }
        port.valid = false;
        let rights = port.options;
        self.note_unsupported(Unsupported::InvalidNotification);
        if rights & OPTIONS_MASK != 0 {
            self.note_unsupported(Unsupported::RightsDeallocation);
        }
        true
    }

    /// `-delegate`; nil (0) by default.
    pub(super) fn delegate(&self, object: u64) -> Option<u64> {
        self.port(object).map(|port| port.delegate)
    }

    /// `-setDelegate:`; nil clears it.
    pub(super) fn set_delegate(&mut self, object: u64, delegate: u64) -> bool {
        let Some(port) = self.ports.get_mut(&object) else {
            return false;
        };
        port.delegate = delegate;
        true
    }

    /// `-scheduleInRunLoop:forMode:`. Records the association; re-scheduling the
    /// same pair is a no-op, matching "already scheduled" behaviour. Records a
    /// ranked missing-API entry because no real source is created.
    pub(super) fn schedule(&mut self, object: u64, run_loop: u64, mode: u64) -> bool {
        let Some(port) = self.ports.get_mut(&object) else {
            return false;
        };
        let pair = (run_loop, mode);
        if !port.schedules.contains(&pair) && port.schedules.len() < MAX_SCHEDULES {
            port.schedules.push(pair);
        }
        self.note_unsupported(Unsupported::RunLoopSource);
        true
    }

    /// `-removeFromRunLoop:forMode:`; removing an unregistered pair is a no-op.
    pub(super) fn unschedule(&mut self, object: u64, run_loop: u64, mode: u64) -> bool {
        let Some(port) = self.ports.get_mut(&object) else {
            return false;
        };
        port.schedules.retain(|&pair| pair != (run_loop, mode));
        true
    }

    /// Counts one hit for an entry point that cannot be honoured.
    pub(super) fn note_unsupported(&mut self, kind: Unsupported) {
        self.missing.entry(kind.weight() as u8).or_default().calls += 1;
    }

    /// Unsupported reasons ordered by impact (weight x calls), highest first.
    pub(super) fn ranked_missing(&self) -> Vec<(Unsupported, u64)> {
        let mut ranked: Vec<(Unsupported, u64)> = self
            .missing
            .iter()
            .filter_map(|(&weight, entry)| {
                let kind = match weight as u64 {
                    w if w == Unsupported::MachPortAllocation as u64 => {
                        Unsupported::MachPortAllocation
                    }
                    w if w == Unsupported::RunLoopSource as u64 => Unsupported::RunLoopSource,
                    w if w == Unsupported::InvalidNotification as u64 => {
                        Unsupported::InvalidNotification
                    }
                    w if w == Unsupported::RightsDeallocation as u64 => {
                        Unsupported::RightsDeallocation
                    }
                    _ => return None,
                };
                Some((kind, entry.calls))
            })
            .collect();
        ranked.sort_by_key(|(kind, calls)| std::cmp::Reverse(kind.weight() * calls));
        ranked
    }

    /// The ranked note for one reason, or `None` if it never happened. `rank`
    /// is 1-based across all recorded reasons.
    pub(super) fn missing_note(&self, kind: Unsupported) -> Option<MissingNote> {
        let calls = self.missing.get(&(kind.weight() as u8))?.calls;
        let ranked = self.ranked_missing();
        let rank = ranked
            .iter()
            .position(|(entry, _)| *entry == kind)
            .map(|index| index + 1)?;
        Some(MissingNote {
            rank,
            impact: kind.weight() * calls,
            calls,
            reason: kind.label(),
        })
    }

    /// One line summarising what is missing, for the session log.
    pub(super) fn missing_summary(&self) -> String {
        let ranked = self.ranked_missing();
        if ranked.is_empty() {
            return "none".to_string();
        }
        ranked
            .iter()
            .take(3)
            .enumerate()
            .map(|(index, (kind, calls))| format!("#{} {} calls={calls}", index + 1, kind.label()))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Shared handling for "no explicit Mach port supplied": there is no Mach
    /// port to allocate, so the object carries `MACH_PORT_NULL`.
    fn resolve_mach_port(&mut self, mach_port: Option<u32>, options: u64) -> u32 {
        let supplied = mach_port.unwrap_or(MACH_PORT_NULL);
        if mach_port.is_none() {
            self.note_unsupported(Unsupported::MachPortAllocation);
        }
        // Creating a port with deallocation options asks the runtime to release
        // Mach rights later; no right exists, so note it once per creation.
        if options & OPTIONS_MASK != 0 {
            self.note_unsupported(Unsupported::RightsDeallocation);
        }
        supplied
    }
}

/// Registers the modelled class with the ObjC runtime: `NSPort` as the abstract
/// base and `NSMachPort` as its concrete subclass, matching Apple's documented
/// "`+[NSPort port]` returns an `NSMachPort`" relationship. Only class methods
/// are listed; instance selectors are matched by `instance_message`.
#[cfg(not(wg_core_only))]
pub(super) fn register_class(objc: &mut ObjcRuntime) {
    objc.register_class("NSPort", Some("NSObject"), Vec::new());
    objc.register_class(
        CLASS_NAME,
        Some("NSPort"),
        ["port", "portWithMachPort:", "portWithMachPort:options:"]
            .iter()
            .map(|name| (*name).to_owned())
            .collect(),
    );
}

/// The concrete class this module models.
#[cfg(not(wg_core_only))]
const CLASS_NAME: &str = "NSMachPort";

#[cfg(not(wg_core_only))]
mod host {
    use super::*;
    use super::{FrameworkState, GuestMemory, StubOutcome};
    use wineglass_runtime::stubs::StubArgs;

    const CLASS: &str = CLASS_NAME;

    fn log_missing(selector: &str, note: Option<MissingNote>) {
        let Some(note) = note else {
            return;
        };
        eprintln!(
            "[wineglass:nsmachport] missing-api rank=#{} [sel] NSMachPort {selector} \
             impact={} calls={} reason={}",
            note.rank, note.impact, note.calls, note.reason
        );
    }

    /// `+[NSMachPort …]`. `NSPort`'s own class methods are not routed here; the
    /// loader's class table sends `+[NSPort port]` to `NSMachPort` per Apple's
    /// documented "port returns an NSMachPort" rule recorded in this module's
    /// header.
    pub fn class_message(
        g: &mut FrameworkState,
        class: &str,
        name: &str,
        a: &StubArgs,
        _mem: &GuestMemory,
    ) -> Option<StubOutcome> {
        if class != CLASS {
            return None;
        }
        match name {
            "port" => {
                let objc = &mut g.objc;
                let created = g.nsmachport.create(None, 0, || objc.alloc_object(CLASS));
                log_missing(
                    name,
                    g.nsmachport.missing_note(Unsupported::MachPortAllocation),
                );
                Some(StubOutcome::Return(created.unwrap_or(0)))
            }
            "portWithMachPort:" => {
                let mach_port = a.args[2] as u32;
                let objc = &mut g.objc;
                let created = g
                    .nsmachport
                    .create(Some(mach_port), 0, || objc.alloc_object(CLASS));
                Some(StubOutcome::Return(created.unwrap_or(0)))
            }
            "portWithMachPort:options:" => {
                let mach_port = a.args[2] as u32;
                let options = a.args[3];
                let objc = &mut g.objc;
                let created = g
                    .nsmachport
                    .create(Some(mach_port), options, || objc.alloc_object(CLASS));
                log_missing(
                    name,
                    g.nsmachport.missing_note(Unsupported::RightsDeallocation),
                );
                Some(StubOutcome::Return(created.unwrap_or(0)))
            }
            _ => None,
        }
    }

    /// `-[NSMachPort …]`. Returns `None` for objects this module does not own so
    /// other handlers can answer.
    pub fn instance_message(
        g: &mut FrameworkState,
        object: u64,
        name: &str,
        a: &StubArgs,
        _mem: &GuestMemory,
    ) -> Option<StubOutcome> {
        if !g.nsmachport.is_port(object) {
            // `init`/`initWithMachPort:` arrive on a freshly allocated object
            // that has no model entry yet.
            let adopts = matches!(
                name,
                "init" | "initWithMachPort:" | "initWithMachPort:options:"
            );
            if !adopts || g.objc.object_class(object) != Some(CLASS) {
                return None;
            }
        }
        match name {
            "init" => {
                let adopted = g.nsmachport.adopt(object, None, 0);
                log_missing(
                    name,
                    g.nsmachport.missing_note(Unsupported::MachPortAllocation),
                );
                Some(StubOutcome::Return(if adopted { object } else { 0 }))
            }
            "initWithMachPort:" => {
                let mach_port = a.args[2] as u32;
                let adopted = g.nsmachport.adopt(object, Some(mach_port), 0);
                Some(StubOutcome::Return(if adopted { object } else { 0 }))
            }
            "initWithMachPort:options:" => {
                let mach_port = a.args[2] as u32;
                let options = a.args[3];
                let adopted = g.nsmachport.adopt(object, Some(mach_port), options);
                log_missing(
                    name,
                    g.nsmachport.missing_note(Unsupported::RightsDeallocation),
                );
                Some(StubOutcome::Return(if adopted { object } else { 0 }))
            }
            "machPort" => {
                let value = g.nsmachport.mach_port(object)?;
                Some(StubOutcome::Return(u64::from(value)))
            }
            "isValid" => {
                let valid = g.nsmachport.is_valid(object)?;
                Some(StubOutcome::Return(u64::from(valid)))
            }
            "invalidate" => {
                g.nsmachport.invalidate(object);
                log_missing(
                    name,
                    g.nsmachport.missing_note(Unsupported::InvalidNotification),
                );
                Some(StubOutcome::Return(0))
            }
            "delegate" => {
                let delegate = g.nsmachport.delegate(object)?;
                Some(StubOutcome::Return(delegate))
            }
            "setDelegate:" => {
                g.nsmachport.set_delegate(object, a.args[2]);
                Some(StubOutcome::Return(0))
            }
            "scheduleInRunLoop:forMode:" => {
                g.nsmachport.schedule(object, a.args[2], a.args[3]);
                log_missing(name, g.nsmachport.missing_note(Unsupported::RunLoopSource));
                Some(StubOutcome::Return(0))
            }
            "removeFromRunLoop:forMode:" => {
                g.nsmachport.unschedule(object, a.args[2], a.args[3]);
                Some(StubOutcome::Return(0))
            }
            _ => None,
        }
    }
}

/// Dispatch entry points for `lib.rs`: `mod host` is private, so the module
/// re-exports the two functions its message chains call.
#[cfg(not(wg_core_only))]
pub(super) use host::{class_message, instance_message};

#[cfg(test)]
mod tests {
    use super::*;

    fn alloc_from(counter: &mut u64) -> impl FnMut() -> u64 + '_ {
        move || {
            *counter += 8;
            *counter
        }
    }

    #[test]
    fn factories_create_one_port_per_call_with_the_supplied_mach_port() {
        let mut ports = Ports::default();
        let mut next = 0x1000;
        let first = ports
            .create(Some(0x1234), 0, alloc_from(&mut next))
            .expect("created");
        let second = ports
            .create(Some(0x1234), 0, alloc_from(&mut next))
            .expect("created");
        assert_ne!(first, second, "each factory call is a new object");
        assert_eq!(ports.mach_port(first), Some(0x1234));
        assert_eq!(ports.mach_port(second), Some(0x1234));
        assert!(ports.is_valid(first).unwrap(), "new ports are valid");
        assert_eq!(
            ports.delegate(first),
            Some(0),
            "-delegate is nil by default"
        );
        assert!(ports.port(first).unwrap().schedules.is_empty());
        assert!(ports
            .missing_note(Unsupported::MachPortAllocation)
            .is_none());
    }

    #[test]
    fn port_without_a_mach_port_is_null_and_recorded() {
        let mut ports = Ports::default();
        let mut next = 0x1000;
        let object = ports.create(None, 0, alloc_from(&mut next)).unwrap();
        assert_eq!(ports.mach_port(object), Some(MACH_PORT_NULL));
        let note = ports
            .missing_note(Unsupported::MachPortAllocation)
            .expect("allocation recorded");
        assert_eq!(note.calls, 1);
        assert_eq!(note.reason, "mach-port-allocation-unavailable");
        assert_eq!(note.rank, 1);
    }

    #[test]
    fn options_keep_only_the_documented_deallocation_bits() {
        let mut ports = Ports::default();
        let mut next = 0x1000;
        let object = ports
            .create(Some(7), u64::MAX, alloc_from(&mut next))
            .unwrap();
        let port = ports.port(object).unwrap();
        assert_eq!(port.options, OPTIONS_MASK);
        assert_eq!(
            port.options & DEALLOCATE_SEND_RIGHT,
            DEALLOCATE_SEND_RIGHT,
            "send-right flag is retained"
        );
        // Deallocation options are acknowledged and recorded as unhonoured.
        let note = ports
            .missing_note(Unsupported::RightsDeallocation)
            .expect("rights recorded");
        assert_eq!(note.calls, 1);
    }

    #[test]
    fn invalidate_marks_invalid_once_and_keeps_mach_port_identity() {
        let mut ports = Ports::default();
        let mut next = 0x1000;
        let object = ports.create(Some(0x99), 0, alloc_from(&mut next)).unwrap();
        assert!(ports.invalidate(object));
        assert_eq!(ports.is_valid(object), Some(false));
        // Apple documents no change to `machPort` on invalidation, so the
        // identity the guest supplied is preserved.
        assert_eq!(ports.mach_port(object), Some(0x99));
        // Repeated invalidation is harmless and does not multiply the note.
        assert!(ports.invalidate(object));
        assert_eq!(ports.is_valid(object), Some(false));
        let note = ports
            .missing_note(Unsupported::InvalidNotification)
            .unwrap();
        assert_eq!(note.calls, 1, "notification shortfall recorded once");
        // Unknown objects are not ports.
        assert!(!ports.invalidate(0xdead));
        assert_eq!(ports.is_valid(0xdead), None);
    }

    #[test]
    fn delegate_is_stored_and_cleared_without_retain() {
        let mut ports = Ports::default();
        let mut next = 0x1000;
        let object = ports.create(Some(1), 0, alloc_from(&mut next)).unwrap();
        assert!(ports.set_delegate(object, 0xabc0));
        assert_eq!(ports.delegate(object), Some(0xabc0));
        assert!(ports.set_delegate(object, 0), "nil clears the delegate");
        assert_eq!(ports.delegate(object), Some(0));
        assert!(!ports.set_delegate(0xdead, 0xabc0));
    }

    #[test]
    fn run_loop_scheduling_is_bookkeeping_and_never_creates_a_source() {
        let mut ports = Ports::default();
        let mut next = 0x1000;
        let object = ports.create(Some(1), 0, alloc_from(&mut next)).unwrap();
        assert!(ports.schedule(object, 0x10, 0x20));
        assert!(
            ports.schedule(object, 0x10, 0x20),
            "re-scheduling is a no-op"
        );
        assert_eq!(ports.port(object).unwrap().schedules, vec![(0x10, 0x20)]);
        assert!(ports.schedule(object, 0x10, 0x30));
        assert_eq!(
            ports.port(object).unwrap().schedules.len(),
            2,
            "distinct mode is a new entry"
        );
        assert!(ports.unschedule(object, 0x10, 0x20));
        assert_eq!(ports.port(object).unwrap().schedules, vec![(0x10, 0x30)]);
        assert!(
            ports.unschedule(object, 0x10, 0x20),
            "removing twice is a no-op"
        );
        let note = ports.missing_note(Unsupported::RunLoopSource).unwrap();
        assert_eq!(
            note.calls, 3,
            "one note per schedule call (three calls above)"
        );
        assert_eq!(note.reason, "run-loop-source-unavailable");
    }

    #[test]
    fn adopt_initializes_an_existing_object_and_respects_bounds() {
        let mut ports = Ports::default();
        assert!(ports.adopt(0x2000, Some(0x44), 0));
        assert_eq!(ports.mach_port(0x2000), Some(0x44));
        assert!(ports.is_valid(0x2000).unwrap());
        assert!(!ports.adopt(0, Some(1), 0), "nil object is not adoptable");

        let mut next = 0;
        for _ in 0..MAX_PORTS {
            // Fill the model; `adopt` on new ids must stop at the cap.
            next += 8;
            let _ = ports.adopt(0x100000 + next, Some(1), 0);
        }
        assert_eq!(ports.len(), MAX_PORTS);
        assert!(!ports.adopt(0x900000, Some(1), 0), "cap reached");
        assert!(ports.create(Some(1), 0, || 0x12345678).is_none());
    }

    #[test]
    fn missing_reasons_are_ranked_by_weight_times_calls() {
        let mut ports = Ports::default();
        // One allocation (weight 4) versus three run-loop sources (weight 3
        // each => 9): run-loop sources must outrank allocation.
        ports.note_unsupported(Unsupported::MachPortAllocation);
        for _ in 0..3 {
            ports.note_unsupported(Unsupported::RunLoopSource);
        }
        let ranked = ports.ranked_missing();
        assert_eq!(ranked[0], (Unsupported::RunLoopSource, 3));
        assert_eq!(ranked[1], (Unsupported::MachPortAllocation, 1));
        assert_eq!(
            ports.missing_summary(),
            "#1 run-loop-source-unavailable calls=3, #2 mach-port-allocation-unavailable calls=1"
        );
        assert_eq!(
            ports.missing_note(Unsupported::RunLoopSource).unwrap().rank,
            1
        );
        assert_eq!(
            ports
                .missing_note(Unsupported::MachPortAllocation)
                .unwrap()
                .rank,
            2
        );
        assert!(ports
            .missing_note(Unsupported::InvalidNotification)
            .is_none());
    }
}
