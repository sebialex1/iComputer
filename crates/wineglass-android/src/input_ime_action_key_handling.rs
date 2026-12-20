//! The soft keyboard's action key: which one to show, and what the guest sees when it
//! is pressed.
//!
//! The launcher's keyboard is a hidden `EditText` that forwards the text-diff of what the
//! user typed. Its action key was hardcoded: `IME_ACTION_DONE` regardless of what the
//! guest asked for, and `onEditorAction` dismissed the keyboard without telling the guest
//! anything. So a guest search field that sets `returnKeyType = .search` got a "Done" key,
//! and when the user pressed it the app never learned that Return had been pressed — the
//! keyboard just went away.
//!
//! This module is the decision layer for both halves:
//!
//!   * [`ime_options`] turns the guest's documented `UIReturnKeyType` into the
//!     `EditorInfo.imeOptions` bits the input method reads, so the key's label and action
//!     match what the guest asked for. Apple documents `returnKeyType` as "the visible
//!     indication of what the Return key does", and that setting it "changes the visible
//!     title of the Return key and typically results in the system dismissing the keyboard
//!     when it is pressed".
//!   * [`press`] turns the action id the input method reports back into what the guest
//!     should receive: an inserted newline, or a submit that dismisses the keyboard. It
//!     also reports when the action that arrived is not the one the guest asked for, which
//!     is the case that used to be invisible.
//!
//! Two honest limitations are encoded rather than hidden:
//!
//!   * Android has five useful actions (`GO`, `SEARCH`, `SEND`, `NEXT`, `DONE`) and iOS has
//!     twelve return-key types. The mappings that cannot be exact — `next` promises to move
//!     to the next field, which a single hidden field cannot do — are marked
//!     [`Exactness::Approximate`] with the reason, so a caller can log them instead of
//!     pretending the keyboard is showing what the guest meant.
//!   * `UIReturnKeyType`'s raw values are not listed in Apple's documentation page, which
//!     names the cases in declaration order. The numbers below follow that order; they are
//!     the `NS_ENUM` ordering, not a value Apple states on that page.
//!
//! Sources: <https://developer.apple.com/documentation/uikit/uitextinputtraits/returnkeytype>
//! ("The visible indication of what the Return key does… changes the visible title of the
//! Return key and typically results in the system dismissing the keyboard when it is
//! pressed"), <https://developer.apple.com/documentation/uikit/uireturnkeytype> (the case
//! list and each case's documented meaning),
//! <https://developer.apple.com/documentation/uikit/uitextfield> ("To respond to taps in
//! the Return key, implement `textFieldShouldReturn(_:)` in the delegate"),
//! <https://developer.android.com/reference/android/view/inputmethod/EditorInfo> (every
//! `IME_ACTION_*` and `IME_FLAG_*` value below, including "Note that `TextView` will
//! automatically set this flag for you on multi-line text" for `IME_FLAG_NO_ENTER_ACTION`).

use std::collections::VecDeque;
use std::sync::Mutex;

// ---------------------------------------------------------------- Android constants

/// No action associated with the editor; let the input method choose.
pub const IME_ACTION_UNSPECIFIED: i32 = 0x0000_0000;
/// There is no available action: the editor wants an Enter key, not a submit key.
pub const IME_ACTION_NONE: i32 = 0x0000_0001;
/// The action key takes the user to the target of the text they typed.
pub const IME_ACTION_GO: i32 = 0x0000_0002;
/// The action key searches for the text the user typed.
pub const IME_ACTION_SEARCH: i32 = 0x0000_0003;
/// The action key delivers the text to its target.
pub const IME_ACTION_SEND: i32 = 0x0000_0004;
/// The action key moves to the next field.
pub const IME_ACTION_NEXT: i32 = 0x0000_0005;
/// The action key accepts the input; typically the input method closes.
pub const IME_ACTION_DONE: i32 = 0x0000_0006;
/// The action key moves to the previous field.
pub const IME_ACTION_PREVIOUS: i32 = 0x0000_0007;
/// Mask selecting the action bits of `imeOptions`.
pub const IME_MASK_ACTION: i32 = 0x0000_00ff;
/// Do not show the input method's extracted (full-screen) text editor.
pub const IME_FLAG_NO_EXTRACT_UI: i32 = 0x1000_0000;
/// Never let the input method go full screen.
pub const IME_FLAG_NO_FULLSCREEN: i32 = 0x0200_0000;
/// Keep the action out of the Enter key's slot, so Enter stays Enter.
pub const IME_FLAG_NO_ENTER_ACTION: i32 = 0x4000_0000;

// ---------------------------------------------------------------- iOS return keys

/// `UIReturnKeyType`: what the Return key is documented to do.
///
/// Raw values follow the `NS_ENUM` declaration order Apple's documentation lists the cases
/// in; see the module note. An unknown raw value is not guessed at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReturnKeyType {
    Default = 0,
    Go = 1,
    Google = 2,
    Join = 3,
    Next = 4,
    Route = 5,
    Search = 6,
    Send = 7,
    Yahoo = 8,
    Done = 9,
    EmergencyCall = 10,
    Continue = 11,
}

impl ReturnKeyType {
    /// Decodes the raw value a guest stored in `returnKeyType`, or `None` for a value
    /// outside the documented set.
    pub fn from_raw(raw: i64) -> Option<Self> {
        Some(match raw {
            0 => ReturnKeyType::Default,
            1 => ReturnKeyType::Go,
            2 => ReturnKeyType::Google,
            3 => ReturnKeyType::Join,
            4 => ReturnKeyType::Next,
            5 => ReturnKeyType::Route,
            6 => ReturnKeyType::Search,
            7 => ReturnKeyType::Send,
            8 => ReturnKeyType::Yahoo,
            9 => ReturnKeyType::Done,
            10 => ReturnKeyType::EmergencyCall,
            11 => ReturnKeyType::Continue,
            _ => return None,
        })
    }

    pub fn raw(self) -> i64 {
        self as i64
    }

    /// The constant name, for the log line that explains what the guest asked for.
    pub fn name(self) -> &'static str {
        match self {
            ReturnKeyType::Default => "UIReturnKeyDefault",
            ReturnKeyType::Go => "UIReturnKeyGo",
            ReturnKeyType::Google => "UIReturnKeyGoogle",
            ReturnKeyType::Join => "UIReturnKeyJoin",
            ReturnKeyType::Next => "UIReturnKeyNext",
            ReturnKeyType::Route => "UIReturnKeyRoute",
            ReturnKeyType::Search => "UIReturnKeySearch",
            ReturnKeyType::Send => "UIReturnKeySend",
            ReturnKeyType::Yahoo => "UIReturnKeyYahoo",
            ReturnKeyType::Done => "UIReturnKeyDone",
            ReturnKeyType::EmergencyCall => "UIReturnKeyEmergencyCall",
            ReturnKeyType::Continue => "UIReturnKeyContinue",
        }
    }

    /// The Android action that best shows what this return key is documented to do.
    ///
    /// Only five actions exist, so four cases are marked approximate and say why: the
    /// keyboard will show the nearest available label rather than the exact one.
    pub fn ime_action(self) -> Mapping {
        match self {
            // "accept the user's input" — Android's done.
            ReturnKeyType::Default | ReturnKeyType::Done => Mapping::exact(IME_ACTION_DONE),
            // "proceed" / "plan a route": both take the user onward, Android's go.
            ReturnKeyType::Go | ReturnKeyType::Route => Mapping::exact(IME_ACTION_GO),
            // "search using Google" / "perform a search" / "search using Yahoo".
            ReturnKeyType::Google | ReturnKeyType::Search | ReturnKeyType::Yahoo => {
                Mapping::exact(IME_ACTION_SEARCH)
            }
            // "send something, such as an email".
            ReturnKeyType::Send => Mapping::exact(IME_ACTION_SEND),
            // "proceed forward" to the next field: Android has NEXT, but the port has one
            // hidden field and cannot move focus, so the label would promise something the
            // host cannot do. Done is the honest label.
            ReturnKeyType::Next => Mapping::approximate(
                IME_ACTION_DONE,
                "next field cannot be focused in a single hidden field",
            ),
            // "join something, such as a meeting": no Android action; accepting the input
            // is the closest thing the keyboard can express.
            ReturnKeyType::Join => {
                Mapping::approximate(IME_ACTION_DONE, "no Android action for joining")
            }
            // "place an emergency phone call": no Android action either, and a done label
            // is deliberately not promising a call.
            ReturnKeyType::EmergencyCall => Mapping::approximate(
                IME_ACTION_DONE,
                "no Android action for an emergency call",
            ),
            // "continue what the user is doing": ambiguous, and Android has nothing closer
            // than accepting the input.
            ReturnKeyType::Continue => {
                Mapping::approximate(IME_ACTION_DONE, "Android has no continue action")
            }
        }
    }
}

/// Whether an action shows what the guest asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exactness {
    /// The Android action means the same thing as the iOS return key.
    Exact,
    /// No Android action means this; the closest label is used instead, and the reason is
    /// recorded so the caller can log it.
    Approximate(&'static str),
}

/// An action choice plus how faithful it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mapping {
    pub action: i32,
    pub exactness: Exactness,
}

impl Mapping {
    fn exact(action: i32) -> Mapping {
        Mapping {
            action,
            exactness: Exactness::Exact,
        }
    }

    fn approximate(action: i32, reason: &'static str) -> Mapping {
        Mapping {
            action,
            exactness: Exactness::Approximate(reason),
        }
    }

    pub fn is_exact(self) -> bool {
        self.exactness == Exactness::Exact
    }

    /// Why the mapping is approximate, or `None` when it is exact.
    pub fn approximation(self) -> Option<&'static str> {
        match self.exactness {
            Exactness::Exact => None,
            Exactness::Approximate(reason) => Some(reason),
        }
    }
}

/// How many lines the guest's text control accepts, which decides whether Enter is a
/// newline or a submit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Editor {
    /// A single-line control: the return key submits.
    SingleLine,
    /// A multi-line control: Enter inserts a newline and the keyboard stays up.
    MultiLine,
}

/// The `imeOptions` integer for the hidden field.
///
/// The two suppression flags are what the shipped field already sets, for a documented
/// reason worth keeping: without them the input method replaces the game with a
/// full-screen text panel in landscape. The action bits are the part that used to be
/// hardcoded to done.
///
/// For a multi-line guest, Android documents that the Enter key should stay Enter rather
/// than be replaced by the action, which is exactly what `IME_FLAG_NO_ENTER_ACTION` does
/// and what `TextView` sets automatically for multi-line text.
pub fn ime_options(return_key: ReturnKeyType, editor: Editor) -> i32 {
    let base = IME_FLAG_NO_EXTRACT_UI | IME_FLAG_NO_FULLSCREEN;
    match editor {
        Editor::SingleLine => base | return_key.ime_action().action,
        Editor::MultiLine => base | IME_ACTION_NONE | IME_FLAG_NO_ENTER_ACTION,
    }
}

/// What the guest should receive when the action key is pressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Insert a newline through the guest's text input path, as a multi-line text view
    /// does for Return. The keyboard stays up.
    Newline,
    /// The user submitted the field: the guest's delegate should hear about it, and the
    /// platform keyboard is dismissed, which Apple documents as the usual result of
    /// pressing the return key.
    Submit(i32),
}

/// The decision for one action-key press.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Press {
    pub outcome: Outcome,
    pub dismiss_keyboard: bool,
    /// The action that arrived is not the one the guest's return key type asked for. This
    /// is worth a log line: it means the input method ignored the hint, and the guest is
    /// about to receive a submit it did not ask for.
    pub mismatch: bool,
    /// The action the input method actually reported, masked to the action bits.
    pub action: i32,
}

/// Decides what a reported editor action means for a field with this return key type.
///
/// `reported` is what `onEditorAction` receives, which is already an action id: the input
/// method maps the key to `IME_ACTION_*` before delivering it. Unspecified and none are
/// the Enter key, which inserts a newline; every real action submits.
pub fn press(reported: i32, return_key: ReturnKeyType, editor: Editor) -> Press {
    let action = reported & IME_MASK_ACTION;
    let expected = return_key.ime_action().action;
    match action {
        IME_ACTION_UNSPECIFIED | IME_ACTION_NONE => Press {
            outcome: Outcome::Newline,
            // Enter does not end the session for a multi-line field. For a single-line
            // field Enter is not a submit either: the guest asked for a submit key, so a
            // bare Enter carries no submit intent to forward.
            dismiss_keyboard: false,
            mismatch: false,
            action,
        },
        // PREVIOUS is only delivered when the app asks for backward navigation, which this
        // field never does, so it should not arrive; if it does, it still means the user
        // ended the editing session.
        IME_ACTION_PREVIOUS => Press {
            outcome: Outcome::Submit(action),
            dismiss_keyboard: true,
            mismatch: true,
            action,
        },
        _ => Press {
            outcome: Outcome::Submit(action),
            dismiss_keyboard: true,
            // A multi-line field expects Enter, so any action is a surprise there.
            mismatch: match editor {
                Editor::MultiLine => true,
                Editor::SingleLine => action != expected,
            },
            action,
        },
    }
}

// ---------------------------------------------------------------- pending actions

/// The state the platform thread and the input method share: what the guest asked for, and
/// which action presses have not reached the guest worker yet.
///
/// Bounded like the hardware-key queue next door: a stuck input method must not grow memory
/// while the guest is busy, and a dropped press is counted rather than silently lost.
#[derive(Debug)]
pub struct ActionKeys {
    return_key: ReturnKeyType,
    editor: Editor,
    pending: VecDeque<Press>,
    dropped: usize,
}

/// Most queued presses kept. Each press is one user tap; anything beyond this is a stuck
/// input method, not a person.
pub const MAX_PENDING: usize = 16;

impl ActionKeys {
    pub const fn new() -> Self {
        ActionKeys {
            return_key: ReturnKeyType::Default,
            editor: Editor::SingleLine,
            pending: VecDeque::new(),
            dropped: 0,
        }
    }

    /// Records the guest's return key type and how many lines its control accepts. Called
    /// when the field is about to be shown, so the next `showKeyboard` uses the right
    /// action.
    pub fn set_return_key(&mut self, return_key: ReturnKeyType, editor: Editor) {
        self.return_key = return_key;
        self.editor = editor;
    }

    pub fn return_key(&self) -> ReturnKeyType {
        self.return_key
    }

    pub fn editor(&self) -> Editor {
        self.editor
    }

    /// The `imeOptions` the Java field should apply for the next show.
    pub fn ime_options(&self) -> i32 {
        ime_options(self.return_key, self.editor)
    }

    /// Records one action press as reported by the input method, returning the decision so
    /// the caller can log a mismatch immediately. Every press is queued for the guest
    /// worker: an Enter and a submit are both things the guest is owed.
    pub fn on_editor_action(&mut self, reported: i32) -> Press {
        let decision = press(reported, self.return_key, self.editor);
        if self.pending.len() >= MAX_PENDING {
            self.dropped += 1;
            return decision;
        }
        self.pending.push_back(decision);
        decision
    }

    /// Takes every press since the last frame, oldest first, so the guest sees the order
    /// the user produced.
    pub fn take(&mut self) -> Vec<Press> {
        self.pending.drain(..).collect()
    }

    pub fn pending(&self) -> usize {
        self.pending.len()
    }

    pub fn dropped(&self) -> usize {
        self.dropped
    }

    /// One line for the log when a press arrives: what the user pressed and what it means.
    pub fn describe(decision: &Press) -> String {
        let action = match decision.action {
            IME_ACTION_UNSPECIFIED => "IME_ACTION_UNSPECIFIED",
            IME_ACTION_NONE => "IME_ACTION_NONE",
            IME_ACTION_GO => "IME_ACTION_GO",
            IME_ACTION_SEARCH => "IME_ACTION_SEARCH",
            IME_ACTION_SEND => "IME_ACTION_SEND",
            IME_ACTION_NEXT => "IME_ACTION_NEXT",
            IME_ACTION_DONE => "IME_ACTION_DONE",
            IME_ACTION_PREVIOUS => "IME_ACTION_PREVIOUS",
            _ => "unknown",
        };
        let outcome = match decision.outcome {
            Outcome::Newline => "newline".to_string(),
            Outcome::Submit(action) => format!("submit({action})"),
        };
        format!(
            "keyboard action: {action} -> {outcome}{}",
            if decision.mismatch {
                ", not the action the guest asked for"
            } else {
                ""
            }
        )
    }
}

impl Default for ActionKeys {
    fn default() -> Self {
        Self::new()
    }
}

/// The process-wide queue, used by the JNI entry points.
pub static ACTIONS: Mutex<ActionKeys> = Mutex::new(ActionKeys::new());

/// Applies a guest hint. Returns the `imeOptions` Java should set, or `None` if the raw
/// value is outside the documented set, in which case the caller keeps the current hint.
pub fn set_guest_return_key(raw: i64, multi_line: bool) -> Option<i32> {
    let return_key = ReturnKeyType::from_raw(raw)?;
    let editor = if multi_line {
        Editor::MultiLine
    } else {
        Editor::SingleLine
    };
    let mut actions = ACTIONS.lock().ok()?;
    actions.set_return_key(return_key, editor);
    Some(actions.ime_options())
}

/// Records one press from the JNI callback and returns the decision for logging.
pub fn record_editor_action(reported: i32) -> Option<Press> {
    ACTIONS.lock().ok().map(|mut actions| actions.on_editor_action(reported))
}

/// Takes the presses the guest worker owes the guest.
pub fn take_presses() -> Vec<Press> {
    ACTIONS
        .lock()
        .map(|mut actions| actions.take())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn android_action_values_match_the_reference_page() {
        assert_eq!(IME_ACTION_UNSPECIFIED, 0x0000_0000);
        assert_eq!(IME_ACTION_NONE, 0x0000_0001);
        assert_eq!(IME_ACTION_GO, 0x0000_0002);
        assert_eq!(IME_ACTION_SEARCH, 0x0000_0003);
        assert_eq!(IME_ACTION_SEND, 0x0000_0004);
        assert_eq!(IME_ACTION_NEXT, 0x0000_0005);
        assert_eq!(IME_ACTION_DONE, 0x0000_0006);
        assert_eq!(IME_ACTION_PREVIOUS, 0x0000_0007);
        assert_eq!(IME_MASK_ACTION, 0x0000_00ff);
        assert_eq!(IME_FLAG_NO_EXTRACT_UI, 0x1000_0000);
        assert_eq!(IME_FLAG_NO_FULLSCREEN, 0x0200_0000);
        assert_eq!(IME_FLAG_NO_ENTER_ACTION, 0x4000_0000);
    }

    #[test]
    fn return_key_types_round_trip_and_reject_garbage() {
        for raw in 0..=11i64 {
            let key = ReturnKeyType::from_raw(raw).unwrap();
            assert_eq!(key.raw(), raw, "{}", key.name());
        }
        assert_eq!(ReturnKeyType::from_raw(0).unwrap(), ReturnKeyType::Default);
        assert_eq!(ReturnKeyType::from_raw(9).unwrap(), ReturnKeyType::Done);
        assert_eq!(
            ReturnKeyType::from_raw(11).unwrap(),
            ReturnKeyType::Continue
        );
        assert_eq!(ReturnKeyType::from_raw(12), None);
        assert_eq!(ReturnKeyType::from_raw(-1), None);
    }

    #[test]
    fn documented_meanings_map_to_the_matching_android_action() {
        // Each expectation is the Android action whose documented meaning matches Apple's
        // wording for the return key; see the table in `ime_action`.
        let exact = [
            (ReturnKeyType::Default, IME_ACTION_DONE),
            (ReturnKeyType::Done, IME_ACTION_DONE),
            (ReturnKeyType::Go, IME_ACTION_GO),
            (ReturnKeyType::Route, IME_ACTION_GO),
            (ReturnKeyType::Google, IME_ACTION_SEARCH),
            (ReturnKeyType::Search, IME_ACTION_SEARCH),
            (ReturnKeyType::Yahoo, IME_ACTION_SEARCH),
            (ReturnKeyType::Send, IME_ACTION_SEND),
        ];
        for (key, action) in exact {
            let mapping = key.ime_action();
            assert_eq!(mapping.action, action, "{}", key.name());
            assert!(mapping.is_exact(), "{} should be exact", key.name());
            assert_eq!(mapping.approximation(), None);
        }
        let approximate = [
            ReturnKeyType::Next,
            ReturnKeyType::Join,
            ReturnKeyType::EmergencyCall,
            ReturnKeyType::Continue,
        ];
        for key in approximate {
            let mapping = key.ime_action();
            assert_eq!(mapping.action, IME_ACTION_DONE, "{}", key.name());
            assert!(!mapping.is_exact(), "{} should be approximate", key.name());
            assert!(
                mapping.approximation().is_some_and(|r| !r.is_empty()),
                "{} needs a reason",
                key.name()
            );
        }
    }

    #[test]
    fn a_search_field_gets_search_not_the_old_hardcoded_done() {
        // The shipped Java always set IME_ACTION_DONE (6). For a search field the guest
        // asked for something else, and this is the number that changes.
        let shipped = IME_FLAG_NO_EXTRACT_UI | IME_FLAG_NO_FULLSCREEN | IME_ACTION_DONE;
        assert_eq!(shipped, 0x1200_0006);
        let fixed = ime_options(ReturnKeyType::Search, Editor::SingleLine);
        assert_eq!(fixed, 0x1200_0003);
        assert_eq!(fixed & IME_MASK_ACTION, IME_ACTION_SEARCH);
        assert_ne!(fixed, shipped);
        // The suppression flags are unchanged: same high bits as before.
        assert_eq!(fixed & !IME_MASK_ACTION, shipped & !IME_MASK_ACTION);
        assert_eq!(ime_options(ReturnKeyType::Send, Editor::SingleLine), 0x1200_0004);
        assert_eq!(ime_options(ReturnKeyType::Go, Editor::SingleLine), 0x1200_0002);
        // An approximate mapping still produces a usable keyboard.
        assert_eq!(
            ime_options(ReturnKeyType::Next, Editor::SingleLine) & IME_MASK_ACTION,
            IME_ACTION_DONE
        );
    }

    #[test]
    fn multiline_fields_keep_enter_as_enter() {
        // Android documents that NO_ENTER_ACTION keeps the action out of the Enter slot and
        // that TextView sets it for multi-line text; that is what a multi-line guest needs.
        let options = ime_options(ReturnKeyType::Default, Editor::MultiLine);
        assert_eq!(options & IME_MASK_ACTION, IME_ACTION_NONE);
        assert_eq!(options & IME_FLAG_NO_ENTER_ACTION, IME_FLAG_NO_ENTER_ACTION);
        assert_eq!(options, 0x1200_0001 | IME_FLAG_NO_ENTER_ACTION);
        assert_eq!(options, 0x5200_0001);
    }

    #[test]
    fn enter_inserts_a_newline_and_leaves_the_keyboard_up() {
        for reported in [IME_ACTION_UNSPECIFIED, IME_ACTION_NONE] {
            let decision = press(reported, ReturnKeyType::Default, Editor::MultiLine);
            assert_eq!(decision.outcome, Outcome::Newline);
            assert!(!decision.dismiss_keyboard);
            assert!(!decision.mismatch);
            assert_eq!(decision.action, reported);
        }
    }

    #[test]
    fn a_matching_action_submits_and_dismisses() {
        let decision = press(IME_ACTION_SEARCH, ReturnKeyType::Search, Editor::SingleLine);
        assert_eq!(decision.outcome, Outcome::Submit(IME_ACTION_SEARCH));
        assert!(decision.dismiss_keyboard, "Apple documents the usual dismissal");
        assert!(!decision.mismatch);
        // Every real action submits, including the ones iOS never asks for.
        for action in [
            IME_ACTION_GO,
            IME_ACTION_SEARCH,
            IME_ACTION_SEND,
            IME_ACTION_NEXT,
            IME_ACTION_DONE,
        ] {
            let decision = press(action, ReturnKeyType::Search, Editor::SingleLine);
            assert_eq!(decision.outcome, Outcome::Submit(action));
            assert_eq!(decision.mismatch, action != IME_ACTION_SEARCH);
        }
    }

    #[test]
    fn a_wrong_action_is_reported_instead_of_being_invisible() {
        // The guest asked for search; the input method sent done anyway.
        let decision = press(IME_ACTION_DONE, ReturnKeyType::Search, Editor::SingleLine);
        assert!(decision.mismatch);
        assert_eq!(decision.outcome, Outcome::Submit(IME_ACTION_DONE));
        // Anonymous or unknown bits are masked off: only the action matters.
        let masked = press(0x1200_0003, ReturnKeyType::Search, Editor::SingleLine);
        assert_eq!(masked.action, IME_ACTION_SEARCH);
        assert!(!masked.mismatch);
        // Previous is never requested by this field, so it is always a surprise.
        let previous = press(IME_ACTION_PREVIOUS, ReturnKeyType::Default, Editor::SingleLine);
        assert!(previous.mismatch);
        assert_eq!(previous.outcome, Outcome::Submit(IME_ACTION_PREVIOUS));
        // Any action on a multi-line field is a surprise: Enter was expected.
        let multi = press(IME_ACTION_DONE, ReturnKeyType::Default, Editor::MultiLine);
        assert!(multi.mismatch);
    }

    #[test]
    fn presses_are_queued_in_order_and_taken_once() {
        let mut keys = ActionKeys::new();
        keys.set_return_key(ReturnKeyType::Send, Editor::SingleLine);
        assert_eq!(keys.ime_options() & IME_MASK_ACTION, IME_ACTION_SEND);
        keys.on_editor_action(IME_ACTION_SEND);
        keys.on_editor_action(IME_ACTION_UNSPECIFIED);
        keys.on_editor_action(IME_ACTION_SEND);
        assert_eq!(keys.pending(), 3);
        let taken = keys.take();
        assert_eq!(taken.len(), 3);
        assert_eq!(taken[0].outcome, Outcome::Submit(IME_ACTION_SEND));
        assert_eq!(taken[1].outcome, Outcome::Newline);
        assert_eq!(taken[2].outcome, Outcome::Submit(IME_ACTION_SEND));
        assert_eq!(keys.pending(), 0);
        assert!(keys.take().is_empty(), "taking twice yields nothing new");
    }

    #[test]
    fn a_stuck_input_method_cannot_grow_the_queue() {
        let mut keys = ActionKeys::new();
        for _ in 0..100 {
            keys.on_editor_action(IME_ACTION_DONE);
        }
        assert_eq!(keys.pending(), MAX_PENDING);
        assert_eq!(keys.dropped(), 100 - MAX_PENDING);
        assert_eq!(keys.take().len(), MAX_PENDING);
    }

    #[test]
    fn the_process_wide_queue_records_and_drains() {
        // Serialised by the mutex; other tests in this module do not touch the static.
        let _ = take_presses();
        assert_eq!(set_guest_return_key(6, false), Some(0x1200_0003));
        let decision = record_editor_action(IME_ACTION_SEARCH).unwrap();
        assert_eq!(decision.outcome, Outcome::Submit(IME_ACTION_SEARCH));
        assert!(!decision.mismatch);
        let taken = take_presses();
        assert_eq!(taken.len(), 1);
        assert!(take_presses().is_empty());
        // An out-of-range raw hint changes nothing and says so.
        assert_eq!(set_guest_return_key(99, false), None);
        assert_eq!(set_guest_return_key(6, false), Some(0x1200_0003));
        assert_eq!(set_guest_return_key(9, true), Some(0x5200_0001));
    }

    #[test]
    fn describe_names_the_action_for_the_log() {
        let decision = press(IME_ACTION_DONE, ReturnKeyType::Search, Editor::SingleLine);
        let line = ActionKeys::describe(&decision);
        assert!(line.contains("IME_ACTION_DONE"), "{line}");
        assert!(line.contains("submit(6)"), "{line}");
        assert!(line.contains("not the action the guest asked for"), "{line}");
        let enter = press(IME_ACTION_UNSPECIFIED, ReturnKeyType::Default, Editor::MultiLine);
        assert_eq!(
            ActionKeys::describe(&enter),
            "keyboard action: IME_ACTION_UNSPECIFIED -> newline"
        );
    }
}
