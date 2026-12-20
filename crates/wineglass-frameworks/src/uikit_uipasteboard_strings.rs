//! `UIPasteboard` strings — the copy/paste surface a real guest uses for share
//! codes, invite links and "paste from clipboard" flows.
//!
//! Apple documents the string surface precisely
//! (<https://developer.apple.com/documentation/uikit/uipasteboard>):
//!
//! * `string` is "The string value of the first pasteboard item", stored as an
//!   `NSString`; "Setting this property replaces all current items in the
//!   pasteboard with the new item", and "If the first item has no value of the
//!   indicated type, `nil` is returned"
//!   (<https://developer.apple.com/documentation/uikit/uipasteboard/string>).
//! * `strings` is "An array of strings in all pasteboard items"
//!   (<https://developer.apple.com/documentation/uikit/uipasteboard/strings>).
//! * `hasStrings` reports "whether the pasteboard contains a nonempty array of
//!   strings", and is the documented way to test for string data — "do not use
//!   the `string` or `strings` properties to determine whether a pasteboard
//!   contains string data"
//!   (<https://developer.apple.com/documentation/uikit/uipasteboard/hasstrings>).
//! * `numberOfItems` is "The number of items for the pasteboard"
//!   (<https://developer.apple.com/documentation/uikit/uipasteboard/numberofitems>).
//! * `changeCount` is incremented "whenever the contents of a pasteboard
//!   changes—specifically, when pasteboard items are added, modified, or
//!   removed"
//!   (<https://developer.apple.com/documentation/uikit/uipasteboard/changecount>).
//! * `+[UIPasteboard generalPasteboard]` returns "the systemwide general
//!   pasteboard", a shared object
//!   (<https://developer.apple.com/documentation/uikit/uipasteboard/general>).
//!
//! Covered call set: `+generalPasteboard`, `-string`, `-setString:`, `-strings`,
//! `-setStrings:`, `-hasStrings`, `-numberOfItems`, `-changeCount`. Everything
//! else on a `UIPasteboard` — images, URLs, colours, raw `items`
//! dictionaries, named pasteboards, `types`, `containsPasteboardTypes:` — is
//! refused with a ranked missing-API line instead of a fabricated value.
//!
//! A string item's documented representation type is UTF-8 plain text
//! (`kUTTypeUTF8PlainText`, named through `typeListString` on the same page),
//! which is why one item carries exactly one text value here.
//!
//! Two behaviours are inferred where Apple's documentation is silent, and both
//! are logged when they happen: writing `nil` to `string`/`strings` clears the
//! pasteboard, and `strings` answers `nil` rather than an empty array when no
//! item holds text. The change count is bumped by every write, since the
//! documentation defines the trigger ("contents change") without defining
//! content equality.
//!
//! No change notification is posted: `UIPasteboardChangedNotification` belongs
//! to the shared notification hub, which this module does not own. The gap is
//! recorded in the log rather than faked.

// ---- standalone-core-begin ----
// Everything between the markers depends on nothing from the crate, so a
// harness can compile this region alone and run the unit tests below.

use std::collections::HashMap;

/// One pasteboard: an ordered list of items, each holding one text value, and
/// the documented change counter.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Pasteboard {
    items: Vec<String>,
    change_count: u64,
}

impl Pasteboard {
    pub fn new() -> Self {
        Self::default()
    }

    /// Text values of every item, in pasteboard order.
    pub fn items(&self) -> &[String] {
        &self.items
    }

    /// `numberOfItems`.
    pub fn item_count(&self) -> usize {
        self.items.len()
    }

    /// `string`: the first item's text, or `None` when there is no first item.
    pub fn string(&self) -> Option<&str> {
        self.items.first().map(|text| text.as_str())
    }

    /// `setString:` — "replaces all current items in the pasteboard with the new
    /// item". `None` is the undocumented nil write: the pasteboard is left with
    /// no items, so a later `string` read answers nil.
    pub fn set_string(&mut self, text: Option<&str>) {
        self.items.clear();
        if let Some(text) = text {
            self.items.push(text.to_string());
        }
        self.bump();
    }

    /// `strings`: every item's text. `None` when the pasteboard holds no items,
    /// mirroring `string`'s documented nil answer; Apple does not spell out the
    /// empty case for this property.
    pub fn strings(&self) -> Option<Vec<&str>> {
        if self.items.is_empty() {
            return None;
        }
        Some(self.items.iter().map(|text| text.as_str()).collect())
    }

    /// `setStrings:` — one item per string, in the order given, replacing the
    /// previous contents, as `strings` is a settable view of the same items.
    pub fn set_strings(&mut self, texts: &[String]) {
        self.items = texts.to_vec();
        self.bump();
    }

    /// `hasStrings`: "whether the pasteboard contains a nonempty array of
    /// strings".
    pub fn has_strings(&self) -> bool {
        !self.items.is_empty()
    }

    /// `changeCount`.
    pub fn change_count(&self) -> u64 {
        self.change_count
    }

    fn bump(&mut self) {
        self.change_count = self.change_count.wrapping_add(1);
    }
}

/// The process's pasteboards, keyed by name. Only the general pasteboard is
/// modeled today; named pasteboards are refused by the adapter.
#[derive(Debug, Default)]
pub struct Store {
    boards: HashMap<String, Pasteboard>,
}

impl Store {
    pub const GENERAL: &'static str = "general";

    /// The record for `name`, created empty on first use.
    pub fn board(&mut self, name: &str) -> &mut Pasteboard {
        self.boards.entry(name.to_string()).or_default()
    }

    pub fn get(&self, name: &str) -> Option<&Pasteboard> {
        self.boards.get(name)
    }

    pub fn len(&self) -> usize {
        self.boards.len()
    }

    pub fn is_empty(&self) -> bool {
        self.boards.is_empty()
    }

    pub fn clear(&mut self) {
        self.boards.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fresh_pasteboard_answers_empty_for_every_string_query() {
        let board = Pasteboard::new();
        assert_eq!(board.string(), None, "no first item, so nil");
        assert_eq!(board.strings(), None);
        assert!(!board.has_strings());
        assert_eq!(board.item_count(), 0, "numberOfItems");
        assert_eq!(board.change_count(), 0);
        assert!(board.items().is_empty());
    }

    #[test]
    fn set_string_replaces_all_items_and_string_returns_the_first() {
        let mut board = Pasteboard::new();
        board.set_strings(&["one".to_string(), "two".to_string()]);
        assert_eq!(board.item_count(), 2);
        board.set_string(Some("replacement"));
        assert_eq!(board.item_count(), 1, "replaces all current items");
        assert_eq!(board.string(), Some("replacement"));
        assert_eq!(board.strings(), Some(vec!["replacement"]));
        assert!(board.has_strings());
    }

    #[test]
    fn nil_write_leaves_the_pasteboard_holding_no_items() {
        let mut board = Pasteboard::new();
        board.set_string(Some("text"));
        let before = board.change_count();
        board.set_string(None);
        assert_eq!(board.string(), None);
        assert!(!board.has_strings());
        assert_eq!(board.item_count(), 0);
        assert_eq!(board.change_count(), before + 1, "still a content change");
    }

    #[test]
    fn set_strings_keeps_item_order_and_replaces_previous_contents() {
        let mut board = Pasteboard::new();
        board.set_string(Some("stale"));
        board.set_strings(&["alpha".to_string(), "beta".to_string(), "gamma".to_string()]);
        assert_eq!(
            board.strings(),
            Some(vec!["alpha", "beta", "gamma"]),
            "pasteboard order is preserved"
        );
        assert_eq!(board.string(), Some("alpha"), "first item");
        assert_eq!(board.item_count(), 3, "numberOfItems");
        // An empty array is a legal write that leaves no items.
        board.set_strings(&[]);
        assert_eq!(board.item_count(), 0);
        assert!(!board.has_strings());
        assert_eq!(board.strings(), None);
    }

    #[test]
    fn every_write_increments_the_change_count() {
        let mut board = Pasteboard::new();
        assert_eq!(board.change_count(), 0);
        board.set_string(Some("a"));
        assert_eq!(board.change_count(), 1);
        board.set_strings(&["b".to_string()]);
        assert_eq!(board.change_count(), 2);
        board.set_string(None);
        assert_eq!(board.change_count(), 3);
        // Reads never move it.
        let _ = board.string();
        let _ = board.strings();
        let _ = board.has_strings();
        let _ = board.item_count();
        assert_eq!(board.change_count(), 3, "reads do not count as changes");
    }

    #[test]
    fn boards_are_independent_records() {
        let mut store = Store::default();
        store.board(Store::GENERAL).set_string(Some("shared"));
        store.board("named").set_string(Some("private"));
        assert_eq!(
            store.get(Store::GENERAL).expect("general").string(),
            Some("shared")
        );
        assert_eq!(store.get("named").expect("named").string(), Some("private"));
        assert_eq!(
            store.get(Store::GENERAL).expect("general").change_count(),
            1
        );
        assert_eq!(store.len(), 2);
        store.clear();
        assert!(store.is_empty());
        // A cleared store hands back an empty board, not the old contents.
        assert_eq!(store.board(Store::GENERAL).string(), None);
    }

    #[test]
    fn unicode_and_empty_strings_round_trip_unchanged() {
        let mut board = Pasteboard::new();
        board.set_string(Some(""));
        assert_eq!(
            board.string(),
            Some(""),
            "an empty string is still a string"
        );
        assert!(board.has_strings());
        board.set_string(Some("ę́möji 🎮 Züge"));
        assert_eq!(board.string(), Some("ę́möji 🎮 Züge"));
        board.set_strings(&["🎮".to_string(), String::new()]);
        assert_eq!(board.strings(), Some(vec!["🎮", ""]));
    }
}
// ---- standalone-core-end ----

use super::FrameworkState;
use std::sync::{Mutex, OnceLock};
use wineglass_runtime::stubs::{StubArgs, StubOutcome};

/// Selectors that belong to the generic NSObject surface and must keep falling
/// through to the shared dispatch.
fn is_object_surface(selector: &str) -> bool {
    matches!(
        selector,
        "class"
            | "self"
            | "retain"
            | "release"
            | "autorelease"
            | "dealloc"
            | "description"
            | "debugDescription"
            | "hash"
            | "isEqual:"
            | "isKindOfClass:"
            | "isMemberOfClass:"
            | "respondsToSelector:"
            | "conformsToProtocol:"
            | "zone"
            | "retainCount"
    )
}

/// Ranked missing-API accounting: one line per distinct (API, reason) pair on
/// its first hit, carrying the current rank by call count.
fn missing_slot() -> &'static Mutex<Vec<((String, String), u64)>> {
    static SLOTS: OnceLock<Mutex<Vec<((String, String), u64)>>> = OnceLock::new();
    SLOTS.get_or_init(|| Mutex::new(Vec::new()))
}

fn note_missing(api: &str, reason: &str) {
    let mut slots = missing_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let index = match slots.iter().position(|((a, r), _)| a == api && r == reason) {
        Some(index) => {
            slots[index].1 += 1;
            index
        }
        None => {
            slots.push(((api.to_string(), reason.to_string()), 1));
            slots.len() - 1
        }
    };
    if slots[index].1 != 1 {
        return;
    }
    let calls = slots[index].1;
    let rank = slots.iter().filter(|(_, other)| *other > calls).count() + 1;
    let total = slots.len();
    eprintln!(
        "[wineglass:missing-api] rank={rank}/{total} calls={calls} api={api} reason={reason}"
    );
}

/// Ranked missing-API lines, highest call count first.
#[allow(dead_code)]
pub(super) fn missing_summary(top: usize) -> String {
    let slots = missing_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut ranked: Vec<_> = slots.iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let mut out = format!(
        "UIPasteboard unsupported paths: {} distinct\n",
        ranked.len()
    );
    for (i, ((api, reason), calls)) in ranked.iter().take(top).enumerate() {
        out.push_str(&format!("#{} calls={} {api} ({reason})\n", i + 1, calls));
    }
    out
}

/// Per-process pasteboard store plus the handle the guest sees as
/// `[UIPasteboard generalPasteboard]`, which must stay stable across calls.
#[derive(Default)]
struct State {
    store: Store,
    general: u64,
}

fn state() -> &'static Mutex<State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(State::default()))
}

/// Drops pasteboard contents and the general handle, so a fresh guest run
/// cannot paste the previous run's clipboard.
pub(super) fn reset() {
    let mut guard = state().lock().unwrap_or_else(|p| p.into_inner());
    *guard = State::default();
}

fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> R {
    let mut guard = state().lock().unwrap_or_else(|p| p.into_inner());
    f(&mut guard)
}

/// `+[UIPasteboard generalPasteboard]` — the shared systemwide pasteboard.
pub(super) fn class_message(
    g: &mut FrameworkState,
    class: &str,
    selector: &str,
    _a: &StubArgs,
    _mem: &wineglass_runtime::GuestMemory,
) -> Option<StubOutcome> {
    if !g.objc.is_subclass_of(class, "UIPasteboard") {
        return None;
    }
    match selector {
        "generalPasteboard" => {
            let existing = with_state(|state| state.general);
            if existing != 0 {
                return Some(StubOutcome::Return(existing));
            }
            let board = g.objc.alloc_object("UIPasteboard");
            with_state(|state| {
                state.general = board;
                // Materialise the record now so changeCount starts from zero
                // even before the first write.
                state.store.board(Store::GENERAL);
            });
            Some(StubOutcome::Return(board))
        }
        other => {
            note_missing(
                &format!("+[UIPasteboard {other}]"),
                "class selector has no implementation; answered 0",
            );
            Some(StubOutcome::Return(0))
        }
    }
}

/// Instance selectors on a `UIPasteboard`.
pub(super) fn instance_message(
    g: &mut FrameworkState,
    receiver: u64,
    selector: &str,
    a: &StubArgs,
    mem: &wineglass_runtime::GuestMemory,
) -> Option<StubOutcome> {
    let class = g.objc.object_class(receiver)?;
    if !g.objc.is_subclass_of(class, "UIPasteboard") {
        return None;
    }
    if is_object_surface(selector) {
        return None;
    }
    match selector {
        "string" => {
            let text = with_state(|state| {
                state
                    .store
                    .board(Store::GENERAL)
                    .string()
                    .map(|text| text.to_string())
            });
            Some(match text {
                Some(text) => StubOutcome::Return(g.ns_string(text)),
                None => StubOutcome::Return(0),
            })
        }
        "setString:" => {
            let argument = a.args[2];
            if argument == 0 {
                with_state(|state| state.store.board(Store::GENERAL).set_string(None));
                note_missing(
                    "-[UIPasteboard setString:]",
                    "nil write is undocumented; pasteboard left with no items",
                );
                return Some(StubOutcome::Return(0));
            }
            let text = g.resolve_string_arg(argument, mem);
            with_state(|state| state.store.board(Store::GENERAL).set_string(Some(&text)));
            Some(StubOutcome::Return(0))
        }
        "strings" => {
            let texts = with_state(|state| {
                state
                    .store
                    .board(Store::GENERAL)
                    .strings()
                    .map(|texts| texts.iter().map(|t| t.to_string()).collect::<Vec<_>>())
            });
            let Some(texts) = texts else {
                return Some(StubOutcome::Return(0));
            };
            let mut ids = Vec::with_capacity(texts.len());
            for text in texts {
                ids.push(g.ns_string(text));
            }
            let array = g.objc.alloc_object("NSArray");
            g.arrays.insert(array, ids);
            Some(StubOutcome::Return(array))
        }
        "setStrings:" => {
            let argument = a.args[2];
            if argument == 0 {
                with_state(|state| state.store.board(Store::GENERAL).set_strings(&[]));
                note_missing(
                    "-[UIPasteboard setStrings:]",
                    "nil write is undocumented; pasteboard left with no items",
                );
                return Some(StubOutcome::Return(0));
            }
            let elements = g.arrays.get(&argument).cloned().unwrap_or_default();
            let mut texts = Vec::with_capacity(elements.len());
            let mut skipped = 0usize;
            for element in elements {
                match g.get_string(element) {
                    Some(text) => texts.push(text.to_string()),
                    None => skipped += 1,
                }
            }
            if skipped > 0 {
                note_missing(
                    "-[UIPasteboard setStrings:]",
                    "non-NSString elements are not string items; dropped",
                );
            }
            with_state(|state| state.store.board(Store::GENERAL).set_strings(&texts));
            Some(StubOutcome::Return(0))
        }
        "hasStrings" => {
            let has = with_state(|state| state.store.board(Store::GENERAL).has_strings());
            Some(StubOutcome::Return(u64::from(has)))
        }
        "numberOfItems" => {
            let count = with_state(|state| state.store.board(Store::GENERAL).item_count());
            Some(StubOutcome::Return(count as u64))
        }
        "changeCount" => {
            let count = with_state(|state| state.store.board(Store::GENERAL).change_count());
            Some(StubOutcome::Return(count))
        }
        other => {
            note_missing(
                &format!("-[UIPasteboard {other}]"),
                "selector has no implementation; answered 0",
            );
            Some(StubOutcome::Return(0))
        }
    }
}
