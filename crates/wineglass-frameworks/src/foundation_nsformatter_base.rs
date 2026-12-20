//! `NSFormatter` base-class semantics.
//!
//! `NSFormatter` is an abstract class: Apple documents `-stringForObjectValue:` and
//! `-getObjectValue:forString:errorDescription:` as raising an exception in their default
//! implementations, `-attributedStringForObjectValue:withDefaultAttributes:` as returning `nil`, and
//! `-editingStringForObjectValue:` as invoking `-stringForObjectValue:`
//! (<https://developer.apple.com/documentation/foundation/formatter>,
//! <https://developer.apple.com/documentation/foundation/formatter/string(for:)>,
//! <https://developer.apple.com/documentation/foundation/formatter/getobjectvalue(_:for:errordescription:)>).
//!
//! A guest game cannot survive an exception raised from a translation layer, so the two abstract
//! methods answer their documented failure value (`nil`, `NO`) and record a ranked missing-API line
//! instead: the call site is visible in the log and the app degrades the way an unimplemented
//! formatter would in a subclass that returned nil. Nothing is invented — a formatter that relies on
//! its own override is unaffected, because a subclass IMP answers before this hook is reached.
use super::*;
use std::sync::{Mutex, OnceLock};
use wineglass_objc::missing::MissingApiLog;

/// The abstract class this model answers for.
const CLASS: &str = "NSFormatter";
/// Ranked missing-API entries echoed per first sighting of a selector.
const MISSING_SUMMARY_TOP: usize = 4;

fn missing_log() -> &'static Mutex<MissingApiLog> {
    static LOG: OnceLock<Mutex<MissingApiLog>> = OnceLock::new();
    LOG.get_or_init(|| Mutex::new(MissingApiLog::new()))
}

/// Records a selector this model does not answer and, on first sighting, emits
/// the ranked missing-API line the runtime uses everywhere else.
fn note_missing(sel: &str, a: &StubArgs) {
    let mut log = missing_log().lock().unwrap_or_else(|p| p.into_inner());
    let first = log.record_selector(Some(CLASS), sel, false, a.on_main_thread, a.call_site);
    if first {
        let summary = log.summary(MISSING_SUMMARY_TOP).replace('\n', " | ");
        eprintln!("[wineglass:missing-api] {summary}");
    }
}

/// Instance-side `NSFormatter` selectors. Only the base class is answered here: a guest subclass
/// IMP and the concrete formatter subclasses keep their own behaviour.
pub(super) fn instance_message(
    g: &mut FrameworkState,
    receiver: u64,
    sel: &str,
    a: &StubArgs,
    _mem: &mut GuestMemory,
) -> Option<StubOutcome> {
    if g.objc.object_class(receiver) != Some(CLASS) {
        return None;
    }
    let value = match sel {
        // Documented: the default implementation returns nil.
        "attributedStringForObjectValue:withDefaultAttributes:" => 0,
        // Documented as invoking -stringForObjectValue:, which is abstract in the base class, so
        // this answers the same nil and records both selectors.
        "editingStringForObjectValue:" => {
            note_missing(sel, a);
            0
        }
        // Documented as raising in the base class; see the module comment for why nil/NO is answered
        // instead, with the call recorded.
        "stringForObjectValue:" | "getObjectValue:forString:errorDescription:" => {
            note_missing(sel, a);
            0
        }
        // Validation defaults to accepting the edit: a formatter that validates overrides these, and
        // refusing every keystroke would make a text field unusable.
        "isPartialStringValid:newEditingString:errorDescription:"
        | "isPartialStringValid:proposedSelectedRange:originalString:originalSelectedRange:errorDescription:" => {
            note_missing(sel, a);
            1
        }
        // `-init` on the base class is NSObject's: the receiver is already the object.
        "init" => return Some(StubOutcome::Return(receiver)),
        _ => return None,
    };
    Some(StubOutcome::Return(value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn args(a2: u64, a3: u64, a4: u64) -> StubArgs<'static> {
        StubArgs {
            name: "objc_msgSend",
            args: [0, 0, a2, a3, a4, 0, 0, 0],
            fp: [0; 8],
            call_site: 0x1000,
            guest_pc: 0,
            on_main_thread: true,
            sp: 0,
            all_regs: [0; 31],
            addr_names: Arc::new(Default::default()),
        }
    }

    fn returned(outcome: Option<StubOutcome>) -> u64 {
        match outcome {
            Some(StubOutcome::Return(value)) => value,
            other => panic!("expected a value, got {other:?}"),
        }
    }

    #[test]
    fn abstract_rendering_answers_nil_and_records_the_selector() {
        let mut g = FrameworkState::new();
        let formatter = g.objc.alloc_object(CLASS);
        let mut mem = GuestMemory::new();
        assert_eq!(
            returned(instance_message(
                &mut g,
                formatter,
                "stringForObjectValue:",
                &args(0x2000, 0, 0),
                &mut mem
            )),
            0
        );
        // `editingStringForObjectValue:` documents that it invokes the abstract method, so it also
        // answers nil.
        assert_eq!(
            returned(instance_message(
                &mut g,
                formatter,
                "editingStringForObjectValue:",
                &args(0x2000, 0, 0),
                &mut mem
            )),
            0
        );
        let summary = missing_log()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .summary(MISSING_SUMMARY_TOP);
        assert!(
            summary.contains("NSFormatter stringForObjectValue:"),
            "{summary}"
        );
        assert!(
            summary.contains("impact="),
            "ranked summary missing impact: {summary}"
        );
    }

    #[test]
    fn parsing_answers_no() {
        let mut g = FrameworkState::new();
        let formatter = g.objc.alloc_object(CLASS);
        let mut mem = GuestMemory::new();
        assert_eq!(
            returned(instance_message(
                &mut g,
                formatter,
                "getObjectValue:forString:errorDescription:",
                &args(0x3004, 0x3008, 0x300C),
                &mut mem
            )),
            0
        );
    }

    #[test]
    fn attributed_string_default_is_nil_without_a_missing_record() {
        let mut g = FrameworkState::new();
        let formatter = g.objc.alloc_object(CLASS);
        let mut mem = GuestMemory::new();
        assert_eq!(
            returned(instance_message(
                &mut g,
                formatter,
                "attributedStringForObjectValue:withDefaultAttributes:",
                &args(0x2000, 0x3000, 0),
                &mut mem
            )),
            0
        );
        // The log is shared with the other tests, so the check is for this selector specifically.
        let summary = missing_log()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .summary(usize::MAX);
        assert!(
            !summary.contains("attributedStringForObjectValue:withDefaultAttributes:"),
            "a documented nil answer must not be recorded as missing: {summary}"
        );
    }

    #[test]
    fn partial_string_validation_accepts_the_edit() {
        let mut g = FrameworkState::new();
        let formatter = g.objc.alloc_object(CLASS);
        let mut mem = GuestMemory::new();
        assert_eq!(
            returned(instance_message(
                &mut g,
                formatter,
                "isPartialStringValid:newEditingString:errorDescription:",
                &args(0x2000, 0x3000, 0x3004),
                &mut mem
            )),
            1
        );
    }

    #[test]
    fn init_answers_the_receiver_and_other_classes_are_untouched() {
        let mut g = FrameworkState::new();
        let formatter = g.objc.alloc_object(CLASS);
        let other = g.objc.alloc_object("NSNumberFormatter");
        let mut mem = GuestMemory::new();
        assert_eq!(
            returned(instance_message(
                &mut g,
                formatter,
                "init",
                &args(0, 0, 0),
                &mut mem
            )),
            formatter
        );
        assert_eq!(
            instance_message(
                &mut g,
                other,
                "stringForObjectValue:",
                &args(0x2000, 0, 0),
                &mut mem
            ),
            None
        );
    }
}
