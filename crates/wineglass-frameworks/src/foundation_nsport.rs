//! `NSPort` messaging semantics for guest games.
//!
//! `foundation_nsmachport.rs` (T078, same wave) owns the `NSMachPort` object:
//! identity, `-isValid`, `-invalidate`, delegate and run-loop scheduling. This
//! module owns the other half of the documented `NSPort` surface, the messages
//! that travel over a port, because that is what a guest actually builds when
//! it uses ports for inter-thread work:
//!
//!   class:    `NSPortMessage`
//!   instance: `-initWithSendPort:receivePort:components:`, `-sendBeforeDate:`,
//!             `-components`, `-sendPort`, `-receivePort`, `-msgid`, `-setMsgid:`
//!
//! Documented behaviour that is honoured here:
//!   - A message has three parts: the send port, the receive (reply) port and
//!     the components array; `components` is documented as an `NSArray` of
//!     `NSData` and `NSPort` objects whose `NSData` contents are in network byte
//!     order. All three `initWithSendPort:…` arguments are optional, so nil is
//!     stored as nil and read back as nil.
//!   - `-components`, `-sendPort` and `-receivePort` return the objects the
//!     message was initialised with (same object, not a copy): a guest that
//!     keeps the array and reads it back through the message must see identical
//!     contents, which is what an `NSArray` identity comparison detects.
//!   - `msgid` starts at 0 and `-setMsgid:` replaces it. The documented type is
//!     `NSInteger`, so the full signed 64-bit range round-trips unchanged.
//!
//! What cannot be honoured is the transport, and it is never faked:
//!   - `-sendBeforeDate:` returns NO. Apple documents the false return for a
//!     failed or timed-out send, and with no Mach IPC in this host the message
//!     cannot leave the process. It does not block either: Apple's rule is that
//!     a send which cannot happen immediately blocks until the deadline, and
//!     blocking the guest on a transfer that will never occur would hang the
//!     frame loop, so the call answers immediately with NO and records both
//!     facts (`no-port-transport`, `send-deadline-not-honoured`).
//!   - Apple's documented error path raises `NSInvalidSendPortException` /
//!     `NSInvalidReceivePortException` for a bad port. Raising an Objective-C
//!     exception from this layer would unwind through Rust frames with no guest
//!     handler installed, so the call returns NO and records
//!     `invalid-port-exception-unavailable` when the send port is absent or not
//!     a valid modelled port.
//!   - The two `NSPort -sendBeforeDate:…:reserved:` methods are documented as
//!     subclass hooks ("should not be called directly"). No port subclass is
//!     modelled here, so they are deliberately not intercepted; a guest calling
//!     them falls through to the runtime's usual unknown-selector accounting
//!     instead of receiving a fabricated result.
//!
//! The `PortMessages` model below is dependency-free (std only) so its tests run
//! against the exact semantics the dispatch layer uses; `wg_core_only` is set
//! only by that standalone harness.
//!
//! Sources: <https://developer.apple.com/documentation/foundation/nsportmessage>,
//! <https://developer.apple.com/documentation/foundation/nsportmessage/1417387-initwithsendport>,
//! <https://developer.apple.com/documentation/foundation/portmessage/send(before:)>,
//! <https://developer.apple.com/documentation/foundation/nsportmessage/components>,
//! <https://developer.apple.com/documentation/foundation/port>,
//! and the Distributed Objects "Message Encapsulation" topic for the components
//! contract (NSData/NSArray, network byte order).

#![allow(unexpected_cfgs)]

// Mirrors every `foundation_*` module: crate-root items (FrameworkState,
// StubOutcome, …) arrive through the parent glob so the dispatch glue below can
// name them as `super::…`. Gated out of the standalone core harness.
#[cfg(not(wg_core_only))]
use super::*;

use std::collections::{BTreeMap, HashMap};

/// Bound on modelled messages: a guest that allocates messages in a loop must
/// not grow host memory without limit. 256 is far above any real port use.
pub(super) const MAX_MESSAGES: usize = 256;

/// One modelled `NSPortMessage`. Object ids are the runtime's; 0 means nil,
/// matching the documented optionality of both ports and the components array.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Message {
    /// `-sendPort`: the port the message is sent through.
    pub send_port: u64,
    /// `-receivePort`: the port replies arrive on.
    pub receive_port: u64,
    /// `-components`: the `NSArray` of `NSData`/`NSPort` components, or nil.
    pub components: u64,
    /// `-msgid` / `-setMsgid:`: documented `NSInteger`, so signed 64-bit.
    pub msgid: i64,
}

impl Message {
    fn new(send_port: u64, receive_port: u64, components: u64) -> Self {
        Self {
            send_port,
            receive_port,
            components,
            // Apple documents no explicit initial msgid value but every
            // documented example sets it before sending and reads 0 otherwise;
            // zero-initialised storage is the only defensible default.
            msgid: 0,
        }
    }
}

/// Why an `NSPort` message entry point cannot be honoured, and what it does
/// instead. Weights drive the ranked missing-API line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Unsupported {
    /// No Mach IPC exists in this host, so no message can be transported.
    NoTransport = 4,
    /// `NSInvalidSendPortException` / `NSInvalidReceivePortException` cannot be
    /// raised from this layer without unwinding through unguarded Rust frames.
    InvalidPortException = 3,
    /// A send that cannot happen immediately is documented to block until the
    /// deadline; blocking the guest frame loop is worse, so the call answers
    /// immediately instead.
    DeadlineNotHonoured = 1,
}

impl Unsupported {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::NoTransport => "no-port-transport",
            Self::InvalidPortException => "invalid-port-exception-unavailable",
            Self::DeadlineNotHonoured => "send-deadline-not-honoured",
        }
    }

    fn weight(self) -> u64 {
        self as u64
    }

    /// Decodes a recorded weight back to its reason; `None` for anything else.
    fn from_weight(weight: u64) -> Option<Self> {
        match weight {
            w if w == Self::NoTransport as u64 => Some(Self::NoTransport),
            w if w == Self::InvalidPortException as u64 => Some(Self::InvalidPortException),
            w if w == Self::DeadlineNotHonoured as u64 => Some(Self::DeadlineNotHonoured),
            _ => None,
        }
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

/// Per-session `NSPortMessage` model. `Default` is what `FrameworkState::new`
/// needs; object ids arrive from the ObjC runtime through the `alloc` closure.
#[derive(Debug, Clone, Default)]
pub(super) struct PortMessages {
    messages: HashMap<u64, Message>,
    missing: BTreeMap<u8, MissingEntry>,
}

impl PortMessages {
    pub(super) fn len(&self) -> usize {
        self.messages.len()
    }

    pub(super) fn is_message(&self, object: u64) -> bool {
        self.messages.contains_key(&object)
    }

    pub(super) fn message(&self, object: u64) -> Option<&Message> {
        self.messages.get(&object)
    }

    /// `-initWithSendPort:receivePort:components:`. Every argument is optional
    /// in Apple's signature, so nil (0) is stored as nil. Returns false only for
    /// a nil receiver or when the model is full; the guest then gets nil back
    /// rather than a half-built message.
    pub(super) fn adopt(
        &mut self,
        object: u64,
        send_port: u64,
        receive_port: u64,
        components: u64,
    ) -> bool {
        if object == 0 {
            return false;
        }
        // Re-initialising an already modelled object is legal (`init` may be
        // called once per allocation, but the model must not leak the old entry).
        if !self.messages.contains_key(&object) && self.messages.len() >= MAX_MESSAGES {
            return false;
        }
        self.messages
            .insert(object, Message::new(send_port, receive_port, components));
        true
    }

    /// Creates a message for `object` allocated by the runtime, at the model cap
    /// returning `None` so the caller can answer nil.
    pub(super) fn create(
        &mut self,
        object: u64,
        send_port: u64,
        receive_port: u64,
        components: u64,
    ) -> Option<u64> {
        if self.adopt(object, send_port, receive_port, components) {
            Some(object)
        } else {
            None
        }
    }

    /// `-sendPort`. `Some(0)` means the message stores nil; `None` means the
    /// object is not a modelled message.
    pub(super) fn send_port(&self, object: u64) -> Option<u64> {
        self.message(object).map(|message| message.send_port)
    }

    /// `-receivePort`; same nil convention as [`Self::send_port`].
    pub(super) fn receive_port(&self, object: u64) -> Option<u64> {
        self.message(object).map(|message| message.receive_port)
    }

    /// `-components`; same nil convention as [`Self::send_port`].
    pub(super) fn components(&self, object: u64) -> Option<u64> {
        self.message(object).map(|message| message.components)
    }

    /// `-msgid`. `None` when the object is not a modelled message.
    pub(super) fn msgid(&self, object: u64) -> Option<i64> {
        self.message(object).map(|message| message.msgid)
    }

    /// `-setMsgid:`; returns false for a non-message receiver, which the caller
    /// reports as an unknown selector rather than pretending it worked.
    pub(super) fn set_msgid(&mut self, object: u64, msgid: i64) -> bool {
        match self.messages.get_mut(&object) {
            Some(message) => {
                message.msgid = msgid;
                true
            }
            None => false,
        }
    }

    /// `-sendBeforeDate:`. `None` when `object` is not a modelled message.
    ///
    /// Always NO: there is no transport. `send_port_valid` is the caller's
    /// lookup of the send port in the port model, used only to decide whether
    /// Apple's invalid-send-port exception path was skipped. The receiver is
    /// never mutated: a failed send leaves the message exactly as it was, so a
    /// guest may retry or inspect it.
    pub(super) fn send_before_date(&mut self, object: u64, send_port_valid: bool) -> Option<bool> {
        let message = self.messages.get(&object)?;
        if !send_port_valid || message.send_port == 0 {
            self.note_unsupported(Unsupported::InvalidPortException);
        }
        self.note_unsupported(Unsupported::NoTransport);
        self.note_unsupported(Unsupported::DeadlineNotHonoured);
        Some(false)
    }

    /// Counts one hit for an entry point that cannot be honoured.
    pub(super) fn note_unsupported(&mut self, kind: Unsupported) {
        self.missing.entry(kind.weight() as u8).or_default().calls += 1;
    }

    /// Records one hit and returns the ranked note for it, for the log line.
    pub(super) fn record(&mut self, kind: Unsupported) -> Option<MissingNote> {
        self.note_unsupported(kind);
        self.missing_note(kind)
    }

    /// Unsupported reasons ordered by impact (weight x calls), highest first.
    pub(super) fn ranked_missing(&self) -> Vec<(Unsupported, u64)> {
        let mut ranked: Vec<(Unsupported, u64)> = self
            .missing
            .iter()
            .filter_map(|(&weight, entry)| {
                Some((Unsupported::from_weight(weight as u64)?, entry.calls))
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
}

#[cfg(not(wg_core_only))]
mod host {
    use super::*;
    use super::{FrameworkState, GuestMemory, StubOutcome};
    use wineglass_runtime::stubs::StubArgs;

    const CLASS: &str = "NSPortMessage";

    fn log_missing(selector: &str, note: Option<MissingNote>) {
        let Some(note) = note else {
            return;
        };
        eprintln!(
            "[wineglass:nsport] missing-api rank=#{} [sel] NSPortMessage {selector} \
             impact={} calls={} reason={}",
            note.rank, note.impact, note.calls, note.reason
        );
    }

    /// `-[NSPortMessage …]`. Returns `None` for objects this module does not
    /// model, so the message chain can try the next module.
    pub(crate) fn instance_message(
        g: &mut FrameworkState,
        object: u64,
        name: &str,
        a: &StubArgs,
        _mem: &GuestMemory,
    ) -> Option<StubOutcome> {
        match name {
            "initWithSendPort:receivePort:components:" => {
                if g.objc.object_class(object) != Some(CLASS) {
                    return None;
                }
                let send_port = a.args[2];
                let receive_port = a.args[3];
                let components = a.args[4];
                match g.nsport.create(object, send_port, receive_port, components) {
                    Some(message) => Some(StubOutcome::Return(message)),
                    // Model full: nil is the only honest answer left.
                    None => Some(StubOutcome::Return(0)),
                }
            }
            "sendBeforeDate:" => {
                if !g.nsport.is_message(object) {
                    return None;
                }
                // A missing or invalid send port is Apple's documented exception
                // path; the model records that it could not be raised.
                let send_port = g.nsport.send_port(object).unwrap_or(0);
                let send_port_valid = g.nsmachport.is_valid(send_port).unwrap_or(false);
                let sent = g.nsport.send_before_date(object, send_port_valid);
                log_missing(name, g.nsport.missing_note(Unsupported::NoTransport));
                log_missing(
                    name,
                    g.nsport.missing_note(Unsupported::InvalidPortException),
                );
                log_missing(
                    name,
                    g.nsport.missing_note(Unsupported::DeadlineNotHonoured),
                );
                Some(StubOutcome::Return(u64::from(sent.unwrap_or(false))))
            }
            "components" => g
                .nsport
                .components(object)
                .map(StubOutcome::Return)
                .or_else(|| non_message(g)),
            "sendPort" => g
                .nsport
                .send_port(object)
                .map(StubOutcome::Return)
                .or_else(|| non_message(g)),
            "receivePort" => g
                .nsport
                .receive_port(object)
                .map(StubOutcome::Return)
                .or_else(|| non_message(g)),
            "msgid" => g
                .nsport
                .msgid(object)
                // NSInteger is returned as its bit pattern; the guest reads the
                // same 64 bits back, so negative ids survive unchanged.
                .map(|msgid| StubOutcome::Return(msgid as u64))
                .or_else(|| non_message(g)),
            "setMsgid:" => {
                if !g.nsport.set_msgid(object, a.args[2] as i64) {
                    return None;
                }
                // Documented return type is void.
                Some(StubOutcome::Return(0))
            }
            _ => None,
        }
    }

    /// `None` means "not this module's object": letting the chain continue is
    /// what keeps a non-message receiver an honest unknown selector instead of
    /// a fabricated nil.
    fn non_message(_g: &mut FrameworkState) -> Option<StubOutcome> {
        None
    }
}

/// Dispatch entry point for `lib.rs`: `mod host` is private, so the module
/// re-exports the function its message chain calls.
#[cfg(not(wg_core_only))]
pub(super) use host::instance_message;

#[cfg(test)]
mod tests {
    use super::*;

    fn message_with(send_port: u64, receive_port: u64, components: u64) -> PortMessages {
        let mut model = PortMessages::default();
        assert!(model.adopt(0x1000, send_port, receive_port, components));
        model
    }

    #[test]
    fn init_stores_ports_and_components_including_nil() {
        let model = message_with(0x2000, 0x3000, 0x4000);
        assert_eq!(model.send_port(0x1000), Some(0x2000));
        assert_eq!(model.receive_port(0x1000), Some(0x3000));
        assert_eq!(model.components(0x1000), Some(0x4000));

        // Every argument of the documented initialiser is optional.
        let mut nil_model = PortMessages::default();
        assert!(nil_model.adopt(0x1100, 0, 0, 0));
        assert_eq!(nil_model.send_port(0x1100), Some(0));
        assert_eq!(nil_model.receive_port(0x1100), Some(0));
        assert_eq!(nil_model.components(0x1100), Some(0));
    }

    #[test]
    fn accessors_return_the_initialised_objects_not_copies() {
        // NSArray identity is the observable check a guest uses: the array it
        // passed in must be the array the message reports.
        let array = 0xdead_beef_u64;
        let model = message_with(0x2000, 0x3000, array);
        assert_eq!(model.components(0x1000), Some(array));
        // Unknown objects answer None, which the glue turns into "not mine".
        assert_eq!(model.components(0x9999), None);
        assert_eq!(model.send_port(0x9999), None);
        assert_eq!(model.receive_port(0x9999), None);
    }

    #[test]
    fn msgid_starts_at_zero_and_round_trips_the_signed_range() {
        let mut model = message_with(0x2000, 0x3000, 0);
        assert_eq!(model.msgid(0x1000), Some(0));
        for value in [7i64, -1, i64::MAX, i64::MIN, 0] {
            assert!(model.set_msgid(0x1000, value));
            assert_eq!(model.msgid(0x1000), Some(value));
        }
        assert!(!model.set_msgid(0x9999, 1), "non-message is not settable");
        assert_eq!(model.msgid(0x9999), None);
    }

    #[test]
    fn send_before_date_answers_no_and_never_mutates_the_message() {
        let mut model = message_with(0x2000, 0x3000, 0x4000);
        model.set_msgid(0x1000, 42);
        let before = model.message(0x1000).cloned().expect("message");

        for _ in 0..3 {
            assert_eq!(model.send_before_date(0x1000, true), Some(false));
        }

        assert_eq!(model.message(0x1000).cloned(), Some(before));
        assert_eq!(model.msgid(0x1000), Some(42));
        assert_eq!(model.send_before_date(0x9999, true), None);
    }

    #[test]
    fn send_records_transport_deadline_and_invalid_port_reasons() {
        let mut model = message_with(0x2000, 0x3000, 0);
        // Valid send port: no exception path to skip.
        assert_eq!(model.send_before_date(0x1000, true), Some(false));
        assert!(model
            .missing_note(Unsupported::InvalidPortException)
            .is_none());
        // Invalid send port: the documented exception path is recorded.
        assert_eq!(model.send_before_date(0x1000, false), Some(false));
        let invalid = model
            .missing_note(Unsupported::InvalidPortException)
            .expect("invalid port noted");
        assert_eq!(invalid.calls, 1);
        assert_eq!(invalid.reason, "invalid-port-exception-unavailable");

        let transport = model
            .missing_note(Unsupported::NoTransport)
            .expect("transport noted");
        assert_eq!(transport.calls, 2, "one per send attempt");
        let deadline = model
            .missing_note(Unsupported::DeadlineNotHonoured)
            .expect("deadline noted");
        assert_eq!(deadline.calls, 2);
        // No transport dominates: weight 4 x 2 calls beats 3 x 1 and 1 x 2.
        assert_eq!(transport.rank, 1);
        assert_eq!(invalid.rank, 2);
    }

    #[test]
    fn nil_send_port_counts_as_the_invalid_port_path() {
        let mut model = message_with(0, 0, 0);
        assert_eq!(model.send_before_date(0x1000, true), Some(false));
        assert!(
            model
                .missing_note(Unsupported::InvalidPortException)
                .is_some(),
            "a nil send port is not a sendable port"
        );
    }

    #[test]
    fn model_is_bounded_and_rejects_nil_receivers() {
        let mut model = PortMessages::default();
        assert!(!model.adopt(0, 1, 2, 3), "nil object is not adoptable");
        for index in 0..MAX_MESSAGES {
            let object = 0x10_0000 + index as u64 * 8;
            assert!(model.adopt(object, 1, 2, 3), "adopt {index}");
        }
        assert_eq!(model.len(), MAX_MESSAGES);
        assert!(
            model.create(0x99_0000, 1, 2, 3).is_none(),
            "cap reached: caller answers nil"
        );
        // Re-initialising an existing object still works at the cap: it replaces
        // the stored message rather than growing the model.
        assert!(model.adopt(0x10_0000, 9, 9, 9));
        assert_eq!(model.send_port(0x10_0000), Some(9));
        assert_eq!(model.len(), MAX_MESSAGES);
    }

    #[test]
    fn ranked_missing_summary_orders_by_weight_times_calls() {
        let mut model = PortMessages::default();
        // Ranked by weight x calls: InvalidPortException 3x2 = 6 outranks
        // NoTransport 4x1 = 4, which outranks DeadlineNotHonoured 1x3 = 3. A
        // count-only sort would order these three the other way round.
        model.note_unsupported(Unsupported::NoTransport);
        for _ in 0..3 {
            model.note_unsupported(Unsupported::DeadlineNotHonoured);
        }
        for _ in 0..2 {
            model.note_unsupported(Unsupported::InvalidPortException);
        }
        let ranked = model.ranked_missing();
        assert_eq!(ranked[0], (Unsupported::InvalidPortException, 2));
        assert_eq!(ranked[1], (Unsupported::NoTransport, 1));
        assert_eq!(ranked[2], (Unsupported::DeadlineNotHonoured, 3));
        assert_eq!(
            model.missing_summary(),
            "#1 invalid-port-exception-unavailable calls=2, #2 no-port-transport calls=1, \
             #3 send-deadline-not-honoured calls=3"
        );
        assert_eq!(
            model.missing_note(Unsupported::NoTransport).unwrap().rank,
            2
        );
        assert_eq!(
            model.missing_note(Unsupported::NoTransport).unwrap().impact,
            4
        );
        assert!(model.missing_summary() != "none");
    }

    #[test]
    fn record_returns_the_note_it_just_counted() {
        let mut model = PortMessages::default();
        assert!(model.missing_note(Unsupported::NoTransport).is_none());
        let note = model.record(Unsupported::NoTransport).expect("note");
        assert_eq!(note.calls, 1);
        assert_eq!(note.rank, 1);
        assert_eq!(note.impact, 4);
        assert_eq!(note.reason, "no-port-transport");
        let second = model.record(Unsupported::NoTransport).expect("note");
        assert_eq!(second.calls, 2);
        assert_eq!(second.impact, 8);
    }

    #[test]
    fn empty_model_reports_no_missing_reasons() {
        let model = PortMessages::default();
        assert_eq!(model.missing_summary(), "none");
        assert!(model.ranked_missing().is_empty());
        assert_eq!(model.len(), 0);
        assert!(!model.is_message(0x1000));
    }
}
