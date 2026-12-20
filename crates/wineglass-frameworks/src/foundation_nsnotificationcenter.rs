//! NSNotificationCenter / NSNotification public semantics.
//!
//! Covered call set (behaves per documented Foundation semantics):
//!
//! Class methods
//! - `+[NSNotificationCenter defaultCenter]` — process-wide singleton.
//! - `+[NSNotification notificationWithName:object:]`
//! - `+[NSNotification notificationWithName:object:userInfo:]`
//!
//! Instance methods on `NSNotificationCenter`
//! - `-addObserver:selector:name:object:` — registers a selector observer.
//!   `name` nil matches every notification name; `object` nil matches every
//!   sender. Duplicate registrations each deliver (Foundation does not dedupe).
//! - `-addObserverForName:object:queue:usingBlock:` — registers a block
//!   observer and returns an opaque token. Delivery to blocks is not supported
//!   yet and is reported through the missing-API log (see below).
//! - `-removeObserver:` — removes every registration for that observer.
//! - `-removeObserver:name:object:` — removes registrations matching the
//!   observer plus the given name and object. Passing nil name / nil object is
//!   a wildcard on the query side.
//! - `-postNotificationName:object:`
//! - `-postNotificationName:object:userInfo:`
//! - `-postNotification:` — posts a notification built by this module.
//!
//! Instance methods on `NSNotification`
//! - `-name`, `-object`, `-userInfo`
//!
//! Posting is synchronous and delivers to matching selector observers in
//! registration order, on the posting thread, by tail-calling each guest
//! `IMP` as `objc_msgSend(observer, selector, notification)`. Delivery to a
//! block observer, or to a selector observer whose method does not resolve to
//! a guest IMP (a native/stub object), cannot be executed; each such path is
//! recorded in a ranked missing-API log and skipped rather than fabricated.
//!
//! State lives in a thread-local because the interpreter runs guest code on a
//! single thread and `defaultCenter` is a process singleton. This keeps the
//! module self-contained (no shared-hub fields in `FrameworkState`).

#![allow(dead_code)]

use super::FrameworkState;
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use wineglass_objc::missing::MissingApiLog;
use wineglass_objc::ObjcRuntime;
use wineglass_runtime::stubs::{GuestCallback, GuestCallbackResult, StubArgs, StubOutcome};
use wineglass_runtime::GuestMemory;

const MAX_REGISTRATIONS: usize = 4096;
const MAX_TEXT: usize = 256;

// ---- Pure registration model (no ObjC dependency; unit-tested directly) ----

#[derive(Clone, Debug, PartialEq, Eq)]
enum Target {
    /// Guest selector observer: the method to call on the observer.
    Selector(String),
    /// Block observer; the block pointer (delivery currently unsupported).
    Block(u64),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Registration {
    /// Observer object id (for selector observers) or opaque token id (blocks).
    observer: u64,
    target: Target,
    /// `None` == wildcard: matches every notification name.
    name: Option<String>,
    /// `0` == wildcard: matches every sender object.
    object: u64,
}

impl Registration {
    /// Delivery match: Foundation treats nil name / nil object as wildcards.
    fn matches(&self, name: &str, object: u64) -> bool {
        let name_ok = self.name.as_deref().map_or(true, |n| n == name);
        let object_ok = self.object == 0 || self.object == object;
        name_ok && object_ok
    }

    /// Removal match for `removeObserver:name:object:`. A wildcard query (nil
    /// name / nil object) matches any stored value on that axis; a concrete
    /// query only removes the identically-keyed registration.
    fn removed_by(&self, observer: u64, name: Option<&str>, object: u64) -> bool {
        if self.observer != observer {
            return false;
        }
        let name_ok = name.map_or(true, |n| self.name.as_deref() == Some(n));
        let object_ok = object == 0 || self.object == object;
        name_ok && object_ok
    }
}

#[derive(Clone, Debug)]
struct Note {
    name: Option<String>,
    object: u64,
    user_info: u64,
}

#[derive(Default)]
struct State {
    registrations: Vec<Registration>,
    /// Notification object id -> contents, for `-name`/`-object`/`-userInfo`
    /// and for `-postNotification:`.
    notes: HashMap<u64, Note>,
    center: Option<u64>,
    missing: MissingApiLog,
}

impl State {
    fn add(&mut self, reg: Registration) -> bool {
        if self.registrations.len() >= MAX_REGISTRATIONS {
            return false;
        }
        self.registrations.push(reg);
        true
    }

    fn remove_all(&mut self, observer: u64) {
        self.registrations.retain(|r| r.observer != observer);
    }

    fn remove_matching(&mut self, observer: u64, name: Option<&str>, object: u64) {
        self.registrations
            .retain(|r| !r.removed_by(observer, name, object));
    }

    /// Registrations that receive a notification, in registration order.
    fn matching(&self, name: &str, object: u64) -> Vec<Registration> {
        self.registrations
            .iter()
            .filter(|r| r.matches(name, object))
            .cloned()
            .collect()
    }
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> R {
    STATE.with(|cell| f(&mut cell.borrow_mut()))
}

#[cfg(test)]
fn reset_for_test() {
    STATE.with(|cell| *cell.borrow_mut() = State::default());
}

// ---- String / selector resolution -----------------------------------------

/// Resolve an NSString argument to its text. Handles our own NSString objects,
/// guest constant CFStrings (`byte pointer at +16, length at +24`), and
/// fall back to a bounded C-string read. `0` (nil) resolves to `None`.
fn resolve_nsstring(g: &FrameworkState, object: u64, mem: &GuestMemory) -> Option<String> {
    if object == 0 {
        return None;
    }
    if let Some(text) = g.strings.get(&object) {
        return Some(text.clone());
    }
    // Constant CFString layout: byte pointer at +16, byte length at +24.
    if let (Ok(ptr), Ok(len)) = (
        mem.read_u64(object.wrapping_add(16)),
        mem.read_u64(object.wrapping_add(24)),
    ) {
        let ptr = ptr & 0x0000_FFFF_FFFF_FFFF;
        if ptr != 0 && (1..=MAX_TEXT as u64).contains(&len) {
            if let Ok(bytes) = mem.read_bytes(ptr, len as usize) {
                if let Ok(text) = String::from_utf8(bytes) {
                    return Some(text);
                }
            }
        }
    }
    mem.read_cstring(object, MAX_TEXT)
        .ok()
        .filter(|s| !s.is_empty())
}

/// Resolve a SEL argument (interned selector id or selector-string pointer).
fn resolve_selector(g: &FrameworkState, sel: u64, mem: &GuestMemory) -> Option<String> {
    if let Some(name) = g.objc.selector_name(sel) {
        return Some(name.to_string());
    }
    let text = mem.read_cstring(sel, MAX_TEXT).ok()?;
    if !text.is_empty() && text.chars().all(|c| c.is_ascii_graphic() || c == ' ') {
        Some(text)
    } else {
        None
    }
}

// ---- Missing-API accounting ------------------------------------------------

fn record_unsupported(reason: &str) {
    with_state(|st| {
        let first =
            st.missing
                .record_selector(Some("NSNotificationCenter"), reason, false, false, 0);
        if first {
            eprintln!("[wineglass:missing-api] {}", st.missing.summary(1));
        }
    });
}

// ---- Class registration ----------------------------------------------------

/// Register the classes this module answers so `objc_getClass` and
/// `NSClassFromString` resolve them. `register_class` is a no-op when a class
/// already exists, so this is safe to call once from `FrameworkState::new`.
pub(super) fn register_class(objc: &mut ObjcRuntime) {
    for name in ["NSNotificationCenter", "NSNotification"] {
        objc.register_class(name, Some("NSObject"), vec![]);
    }
}

// ---- Class methods ---------------------------------------------------------

pub(super) fn class_message(
    g: &mut FrameworkState,
    class: &str,
    name: &str,
    a: &StubArgs,
    mem: &GuestMemory,
) -> Option<StubOutcome> {
    match class {
        "NSNotificationCenter" if name == "defaultCenter" => {
            Some(StubOutcome::Return(default_center(g)))
        }
        "NSNotification" if name == "notificationWithName:object:" => {
            Some(StubOutcome::Return(make_notification(g, a, mem, false)))
        }
        "NSNotification" if name == "notificationWithName:object:userInfo:" => {
            Some(StubOutcome::Return(make_notification(g, a, mem, true)))
        }
        _ => None,
    }
}

fn default_center(g: &mut FrameworkState) -> u64 {
    STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        if let Some(id) = st.center {
            return id;
        }
        let id = g.objc.alloc_object("NSNotificationCenter");
        st.center = Some(id);
        id
    })
}

fn make_notification(
    g: &mut FrameworkState,
    a: &StubArgs,
    mem: &GuestMemory,
    with_info: bool,
) -> u64 {
    let name = resolve_nsstring(g, a.args[2], mem);
    let object = a.args[3];
    let user_info = if with_info { a.args[4] } else { 0 };
    let id = g.objc.alloc_object("NSNotification");
    with_state(|st| {
        st.notes.insert(
            id,
            Note {
                name,
                object,
                user_info,
            },
        );
    });
    id
}

// ---- Instance methods ------------------------------------------------------

pub(super) fn instance_message(
    g: &mut FrameworkState,
    object: u64,
    name: &str,
    a: &StubArgs,
    mem: &GuestMemory,
) -> Option<StubOutcome> {
    let class = g.objc.object_class(object)?.to_string();
    if g.objc.is_subclass_of(&class, "NSNotification")
        && !g.objc.is_subclass_of(&class, "NSNotificationCenter")
    {
        return notification_message(g, object, name, a, mem);
    }
    if g.objc.is_subclass_of(&class, "NSNotificationCenter") {
        return center_message(g, name, a, mem);
    }
    None
}

fn notification_message(
    g: &mut FrameworkState,
    object: u64,
    name: &str,
    a: &StubArgs,
    mem: &GuestMemory,
) -> Option<StubOutcome> {
    let value = |st: &State| st.notes.get(&object).cloned();
    match name {
        "initWithName:object:userInfo:" | "initWithName:object:" => {
            let note_name = resolve_nsstring(g, a.args[2], mem);
            let sender = a.args[3];
            let user_info = if name == "initWithName:object:userInfo:" {
                a.args[4]
            } else {
                0
            };
            with_state(|st| {
                st.notes.insert(
                    object,
                    Note {
                        name: note_name,
                        object: sender,
                        user_info,
                    },
                );
            });
            Some(StubOutcome::Return(object))
        }
        "name" => {
            let stored = with_state(|st| value(st).and_then(|n| n.name));
            Some(StubOutcome::Return(
                stored.map(|s| g.ns_string(s)).unwrap_or(0),
            ))
        }
        "object" => {
            let sender = with_state(|st| value(st).map(|n| n.object).unwrap_or(0));
            Some(StubOutcome::Return(sender))
        }
        "userInfo" => {
            let info = with_state(|st| value(st).map(|n| n.user_info).unwrap_or(0));
            Some(StubOutcome::Return(info))
        }
        _ => None,
    }
}

fn center_message(
    g: &mut FrameworkState,
    name: &str,
    a: &StubArgs,
    mem: &GuestMemory,
) -> Option<StubOutcome> {
    match name {
        "addObserver:selector:name:object:" => {
            let observer = a.args[2];
            let selector = resolve_selector(g, a.args[3], mem);
            let note_name = resolve_nsstring(g, a.args[4], mem);
            let sender = a.args[5];
            let Some(selector) = selector else {
                record_unsupported("addObserver:selector:name:object: with unresolvable selector");
                return Some(StubOutcome::Return(0));
            };
            let added = with_state(|st| {
                st.add(Registration {
                    observer,
                    target: Target::Selector(selector),
                    name: note_name,
                    object: sender,
                })
            });
            if !added {
                record_unsupported("addObserver:selector:name:object: registration table full");
            }
            Some(StubOutcome::Return(0))
        }
        "addObserverForName:object:queue:usingBlock:" => {
            let note_name = resolve_nsstring(g, a.args[2], mem);
            let sender = a.args[3];
            let block = a.args[5];
            // A fresh opaque token, returned to the caller to pass to
            // -removeObserver:. The queue argument is ignored: delivery is
            // synchronous on the posting thread (documented below).
            let token = g.objc.alloc_object("NSObject");
            let added = with_state(|st| {
                st.add(Registration {
                    observer: token,
                    target: Target::Block(block),
                    name: note_name,
                    object: sender,
                })
            });
            if !added {
                record_unsupported("addObserverForName:object:queue:usingBlock: table full");
                return Some(StubOutcome::Return(0));
            }
            Some(StubOutcome::Return(token))
        }
        "removeObserver:" => {
            let observer = a.args[2];
            with_state(|st| st.remove_all(observer));
            Some(StubOutcome::Return(0))
        }
        "removeObserver:name:object:" => {
            let observer = a.args[2];
            let note_name = resolve_nsstring(g, a.args[3], mem);
            let sender = a.args[4];
            with_state(|st| st.remove_matching(observer, note_name.as_deref(), sender));
            Some(StubOutcome::Return(0))
        }
        "postNotificationName:object:" => {
            let notification = make_notification(g, a, mem, false);
            Some(post_by_object(g, notification))
        }
        "postNotificationName:object:userInfo:" => {
            let notification = make_notification(g, a, mem, true);
            Some(post_by_object(g, notification))
        }
        "postNotification:" => {
            let notification = a.args[2];
            Some(post_by_object(g, notification))
        }
        _ => None,
    }
}

fn post_by_object(g: &mut FrameworkState, notification: u64) -> StubOutcome {
    let contents = with_state(|st| st.notes.get(&notification).cloned());
    let Some(note) = contents else {
        // Posting a notification this module did not create; nothing to match
        // on. Do not fabricate delivery.
        return StubOutcome::Return(0);
    };
    let name = note.name.unwrap_or_default();
    deliver(g, notification, &name, note.object)
}

/// One pending guest call in a synchronous delivery chain.
struct Frame {
    imp: u64,
    observer: u64,
    selector: u64,
}

/// Drives the ordered delivery of one notification to every matching selector
/// observer, one tail-call at a time. All callback data is captured up front so
/// the resume closures never need framework state.
struct Post {
    frames: Mutex<VecDeque<Frame>>,
    notification: u64,
}

impl Post {
    fn drive(self: &Arc<Self>) -> GuestCallbackResult {
        let frame = {
            let mut frames = self.frames.lock().unwrap_or_else(|e| e.into_inner());
            frames.pop_front()
        };
        match frame {
            None => GuestCallbackResult::Return(0),
            Some(frame) => {
                let me = Arc::clone(self);
                let notification = self.notification;
                GuestCallbackResult::Call(GuestCallback::new(
                    frame.imp,
                    [frame.observer, frame.selector, notification, 0, 0, 0, 0, 0],
                    move |_ret, _mem| me.drive(),
                ))
            }
        }
    }
}

/// Resolve matching registrations into an ordered guest-call plan. Selector
/// observers become callable frames (in registration order); block observers
/// and unresolvable observers are reported and skipped.
fn plan_frames(g: &mut FrameworkState, matching: &[Registration]) -> VecDeque<Frame> {
    let mut frames = VecDeque::new();
    for reg in matching {
        match &reg.target {
            Target::Selector(selector) => {
                let observer_class = g.objc.object_class(reg.observer).map(|s| s.to_string());
                let imp = observer_class
                    .as_deref()
                    .and_then(|class| g.objc.lookup_guest_imp(class, selector));
                match imp {
                    Some(imp) => {
                        let selector_id = g.objc.intern_selector(selector);
                        frames.push_back(Frame {
                            imp,
                            observer: reg.observer,
                            selector: selector_id,
                        });
                    }
                    None => {
                        // Observer method is not a guest IMP (native/stub
                        // object or unimplemented selector): cannot execute.
                        record_unsupported("selector-observer delivery has no guest IMP");
                    }
                }
            }
            Target::Block(_) => {
                // Block invocation (Swift thunks, captured context) is not
                // modelled here; report rather than fabricate a callback.
                record_unsupported("block-observer delivery unsupported");
            }
        }
    }
    frames
}

fn deliver(g: &mut FrameworkState, notification: u64, name: &str, object: u64) -> StubOutcome {
    let matching = with_state(|st| st.matching(name, object));
    let frames = plan_frames(g, &matching);
    if frames.is_empty() {
        return StubOutcome::Return(0);
    }
    let post = Arc::new(Post {
        frames: Mutex::new(frames),
        notification,
    });
    match post.drive() {
        GuestCallbackResult::Call(cb) => StubOutcome::GuestCallback(cb),
        GuestCallbackResult::Return(value) => StubOutcome::Return(value),
        GuestCallbackResult::Fail(_) => StubOutcome::Return(0),
    }
}

#[cfg(test)]
mod tests {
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

    fn setup() -> (FrameworkState, GuestMemory) {
        reset_for_test();
        (FrameworkState::new(), GuestMemory::new())
    }

    fn center(g: &mut FrameworkState, mem: &GuestMemory) -> u64 {
        match class_message(
            g,
            "NSNotificationCenter",
            "defaultCenter",
            &args([0; 8]),
            mem,
        ) {
            Some(StubOutcome::Return(id)) if id != 0 => id,
            other => panic!("defaultCenter failed: {other:?}"),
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

    // --- method family: defaultCenter singleton ---
    #[test]
    fn default_center_is_one_shared_instance() {
        let (mut g, mem) = setup();
        let first = center(&mut g, &mem);
        let second = center(&mut g, &mem);
        assert_eq!(first, second);
        assert_eq!(g.objc.object_class(first), Some("NSNotificationCenter"));
    }

    // --- class registration for objc_getClass / NSClassFromString ---
    #[test]
    fn register_class_makes_classes_resolvable() {
        let mut g = FrameworkState::new();
        register_class(&mut g.objc);
        assert!(g.objc.is_subclass_of("NSNotificationCenter", "NSObject"));
        assert!(g.objc.is_subclass_of("NSNotification", "NSObject"));
    }

    // --- method family: registration matching (pure model) ---
    #[test]
    fn registration_matches_name_and_object_wildcards() {
        let named = Registration {
            observer: 1,
            target: Target::Selector("x:".into()),
            name: Some("A".into()),
            object: 0,
        };
        assert!(named.matches("A", 42)); // object wildcard, name equal
        assert!(!named.matches("B", 42)); // name mismatch

        let concrete = Registration {
            observer: 1,
            target: Target::Selector("x:".into()),
            name: Some("A".into()),
            object: 7,
        };
        assert!(concrete.matches("A", 7));
        assert!(!concrete.matches("A", 8)); // sender mismatch

        let wildcard = Registration {
            observer: 1,
            target: Target::Selector("x:".into()),
            name: None,
            object: 0,
        };
        assert!(wildcard.matches("anything", 0));
        assert!(wildcard.matches("anything", 99));
    }

    #[test]
    fn duplicate_registrations_all_match() {
        let (mut g, mem) = setup();
        let c = center(&mut g, &mem);
        let observer = g.objc.alloc_object("Observer");
        let sel = g.objc.intern_selector("handle:");
        for _ in 0..2 {
            send(
                &mut g,
                c,
                "addObserver:selector:name:object:",
                [c, sel, observer, sel, 0, 0, 0, 0],
                &mem,
            );
        }
        let n = with_state(|st| st.matching("whatever", 0).len());
        assert_eq!(n, 2, "Foundation delivers once per registration");
    }

    // --- method family: addObserver:selector:name:object: ---
    #[test]
    fn add_selector_observer_registers_a_guest_observer() {
        let (mut g, mem) = setup();
        let c = center(&mut g, &mem);
        let class = g.objc.register_class("Observer", Some("NSObject"), vec![]);
        let sel = g.objc.intern_selector("handle:");
        g.objc.add_method(class, sel, 0x1234);
        let observer = g.objc.alloc_object("Observer");
        send(
            &mut g,
            c,
            "addObserver:selector:name:object:",
            [c, sel, observer, sel, 0, 0, 0, 0],
            &mem,
        );
        let regs = with_state(|st| st.registrations.clone());
        assert_eq!(regs.len(), 1);
        assert_eq!(regs[0].observer, observer);
        assert_eq!(regs[0].target, Target::Selector("handle:".into()));
        assert_eq!(regs[0].name, None);
        assert_eq!(regs[0].object, 0);
    }

    // --- method family: removeObserver: ---
    #[test]
    fn remove_observer_clears_every_registration() {
        let (mut g, mem) = setup();
        let c = center(&mut g, &mem);
        let sel = g.objc.intern_selector("handle:");
        let a = g.objc.alloc_object("Observer");
        let b = g.objc.alloc_object("Observer");
        send(
            &mut g,
            c,
            "addObserver:selector:name:object:",
            [c, sel, a, sel, 0, 0, 0, 0],
            &mem,
        );
        send(
            &mut g,
            c,
            "addObserver:selector:name:object:",
            [c, sel, a, sel, 0, 0, 0, 0],
            &mem,
        );
        send(
            &mut g,
            c,
            "addObserver:selector:name:object:",
            [c, sel, b, sel, 0, 0, 0, 0],
            &mem,
        );
        send(&mut g, c, "removeObserver:", [c, 0, a, 0, 0, 0, 0, 0], &mem);
        let regs = with_state(|st| st.registrations.clone());
        assert_eq!(regs.len(), 1);
        assert_eq!(regs[0].observer, b);
    }

    // --- method family: removeObserver:name:object: ---
    #[test]
    fn remove_observer_name_object_filters_precisely() {
        let (mut g, mem) = setup();
        let c = center(&mut g, &mem);
        let observer = g.objc.alloc_object("Observer");
        let sel = g.objc.intern_selector("handle:");
        let name_a = g.ns_string("A".into());
        let name_b = g.ns_string("B".into());
        // A/all, A/sender7, B/all, wildcard.
        send(
            &mut g,
            c,
            "addObserver:selector:name:object:",
            [c, sel, observer, sel, name_a, 0, 0, 0],
            &mem,
        );
        send(
            &mut g,
            c,
            "addObserver:selector:name:object:",
            [c, sel, observer, sel, name_a, 7, 0, 0],
            &mem,
        );
        send(
            &mut g,
            c,
            "addObserver:selector:name:object:",
            [c, sel, observer, sel, name_b, 0, 0, 0],
            &mem,
        );
        send(
            &mut g,
            c,
            "addObserver:selector:name:object:",
            [c, sel, observer, sel, 0, 0, 0, 0],
            &mem,
        );
        // Remove only name A with sender 7.
        send(
            &mut g,
            c,
            "removeObserver:name:object:",
            [c, 0, observer, name_a, 7, 0, 0, 0],
            &mem,
        );
        let regs = with_state(|st| st.registrations.clone());
        assert_eq!(regs.len(), 3);
        assert!(!regs
            .iter()
            .any(|r| r.name.as_deref() == Some("A") && r.object == 7));
        assert!(regs
            .iter()
            .any(|r| r.name.as_deref() == Some("A") && r.object == 0));
        assert!(regs.iter().any(|r| r.name.is_none()));
    }

    // --- method family: notification accessors ---
    #[test]
    fn notification_accessors_report_stored_values() {
        let (mut g, mem) = setup();
        let name = g.ns_string("Evt".into());
        let info = g.ns_string("payload".into());
        let note = match class_message(
            &mut g,
            "NSNotification",
            "notificationWithName:object:userInfo:",
            &args([0, 0, name, 42, info, 0, 0, 0]),
            &mem,
        ) {
            Some(StubOutcome::Return(id)) => id,
            other => panic!("notificationWithName failed: {other:?}"),
        };
        assert_eq!(
            send(&mut g, note, "object", [note, 0, 0, 0, 0, 0, 0, 0], &mem),
            Some(StubOutcome::Return(42))
        );
        assert_eq!(
            send(&mut g, note, "userInfo", [note, 0, 0, 0, 0, 0, 0, 0], &mem),
            Some(StubOutcome::Return(info))
        );
        // `-name` returns an equivalent NSString (identity is not contractual).
        let returned = match send(&mut g, note, "name", [note, 0, 0, 0, 0, 0, 0, 0], &mem) {
            Some(StubOutcome::Return(id)) => g.get_string(id).map(|s| s.to_string()),
            other => panic!("name failed: {other:?}"),
        };
        assert_eq!(returned.as_deref(), Some("Evt"));
    }

    #[test]
    fn notification_without_userinfo_reports_nil() {
        let (mut g, mem) = setup();
        let name = g.ns_string("Evt".into());
        let note = match class_message(
            &mut g,
            "NSNotification",
            "notificationWithName:object:",
            &args([0, 0, name, 0, 0, 0, 0, 0]),
            &mem,
        ) {
            Some(StubOutcome::Return(id)) => id,
            other => panic!("notificationWithName failed: {other:?}"),
        };
        assert_eq!(
            send(&mut g, note, "userInfo", [note, 0, 0, 0, 0, 0, 0, 0], &mem),
            Some(StubOutcome::Return(0))
        );
        assert_eq!(
            send(&mut g, note, "object", [note, 0, 0, 0, 0, 0, 0, 0], &mem),
            Some(StubOutcome::Return(0))
        );
    }

    #[test]
    fn init_with_name_object_userinfo_populates_accessors() {
        let (mut g, mem) = setup();
        let name = g.ns_string("Evt".into());
        let info = g.ns_string("payload".into());
        let note = g.objc.alloc_object("NSNotification");
        let out = send(
            &mut g,
            note,
            "initWithName:object:userInfo:",
            [note, 0, name, 42, info, 0, 0, 0],
            &mem,
        );
        assert_eq!(out, Some(StubOutcome::Return(note)));
        assert_eq!(
            send(&mut g, note, "object", [note, 0, 0, 0, 0, 0, 0, 0], &mem),
            Some(StubOutcome::Return(42))
        );
        assert_eq!(
            send(&mut g, note, "userInfo", [note, 0, 0, 0, 0, 0, 0, 0], &mem),
            Some(StubOutcome::Return(info))
        );
        let returned = match send(&mut g, note, "name", [note, 0, 0, 0, 0, 0, 0, 0], &mem) {
            Some(StubOutcome::Return(id)) => g.get_string(id).map(|s| s.to_string()),
            other => panic!("name failed: {other:?}"),
        };
        assert_eq!(returned.as_deref(), Some("Evt"));
    }

    // --- method family: posting delivers to selector observers ---
    #[test]
    fn post_delivers_to_matching_guest_observer() {
        let (mut g, mem) = setup();
        let c = center(&mut g, &mem);
        let class = g.objc.register_class("Observer", Some("NSObject"), vec![]);
        let sel = g.objc.intern_selector("handle:");
        g.objc.add_method(class, sel, 0x2000);
        let observer = g.objc.alloc_object("Observer");
        let name = g.ns_string("Evt".into());
        send(
            &mut g,
            c,
            "addObserver:selector:name:object:",
            [c, sel, observer, sel, name, 0, 0, 0],
            &mem,
        );
        // Post the same name: delivery must produce a guest callback.
        let out = send(
            &mut g,
            c,
            "postNotificationName:object:",
            [c, sel, name, 0, 0, 0, 0, 0],
            &mem,
        );
        assert!(
            matches!(out, Some(StubOutcome::GuestCallback(_))),
            "expected a guest callback, got {out:?}"
        );
    }

    #[test]
    fn post_without_matching_observers_returns_zero() {
        let (mut g, mem) = setup();
        let c = center(&mut g, &mem);
        let name = g.ns_string("Evt".into());
        let out = send(
            &mut g,
            c,
            "postNotificationName:object:",
            [c, 0, name, 0, 0, 0, 0, 0],
            &mem,
        );
        assert_eq!(out, Some(StubOutcome::Return(0)));
    }

    #[test]
    fn post_respects_sender_object_filter() {
        let (mut g, mem) = setup();
        let c = center(&mut g, &mem);
        let class = g.objc.register_class("Observer", Some("NSObject"), vec![]);
        let sel = g.objc.intern_selector("handle:");
        g.objc.add_method(class, sel, 0x2000);
        let observer = g.objc.alloc_object("Observer");
        let name = g.ns_string("Evt".into());
        // Registered for sender 0x55 only.
        send(
            &mut g,
            c,
            "addObserver:selector:name:object:",
            [c, sel, observer, sel, name, 0x55, 0, 0],
            &mem,
        );
        // Post from a different sender: no delivery.
        let miss = send(
            &mut g,
            c,
            "postNotificationName:object:",
            [c, 0, name, 0x99, 0, 0, 0, 0],
            &mem,
        );
        assert_eq!(miss, Some(StubOutcome::Return(0)));
        // Post from the matching sender: delivery.
        let hit = send(
            &mut g,
            c,
            "postNotificationName:object:",
            [c, 0, name, 0x55, 0, 0, 0, 0],
            &mem,
        );
        assert!(
            matches!(hit, Some(StubOutcome::GuestCallback(_))),
            "got {hit:?}"
        );
    }

    #[test]
    fn wildcard_name_observer_receives_any_notification() {
        let (mut g, mem) = setup();
        let c = center(&mut g, &mem);
        let class = g.objc.register_class("Observer", Some("NSObject"), vec![]);
        let sel = g.objc.intern_selector("handle:");
        g.objc.add_method(class, sel, 0x2000);
        let observer = g.objc.alloc_object("Observer");
        // name nil == wildcard for all notification names.
        send(
            &mut g,
            c,
            "addObserver:selector:name:object:",
            [c, sel, observer, sel, 0, 0, 0, 0],
            &mem,
        );
        let name = g.ns_string("Anything".into());
        let out = send(
            &mut g,
            c,
            "postNotificationName:object:",
            [c, 0, name, 0, 0, 0, 0, 0],
            &mem,
        );
        assert!(
            matches!(out, Some(StubOutcome::GuestCallback(_))),
            "got {out:?}"
        );
    }

    #[test]
    fn post_existing_notification_delivers() {
        let (mut g, mem) = setup();
        let c = center(&mut g, &mem);
        let class = g.objc.register_class("Observer", Some("NSObject"), vec![]);
        let sel = g.objc.intern_selector("handle:");
        g.objc.add_method(class, sel, 0x2000);
        let observer = g.objc.alloc_object("Observer");
        let name = g.ns_string("Evt".into());
        send(
            &mut g,
            c,
            "addObserver:selector:name:object:",
            [c, sel, observer, sel, name, 0, 0, 0],
            &mem,
        );
        let note = match class_message(
            &mut g,
            "NSNotification",
            "notificationWithName:object:",
            &args([0, 0, name, 0, 0, 0, 0, 0]),
            &mem,
        ) {
            Some(StubOutcome::Return(id)) => id,
            other => panic!("build failed: {other:?}"),
        };
        let out = send(
            &mut g,
            c,
            "postNotification:",
            [c, 0, note, 0, 0, 0, 0, 0],
            &mem,
        );
        assert!(
            matches!(out, Some(StubOutcome::GuestCallback(_))),
            "got {out:?}"
        );
    }

    // --- method family: addObserverForName:object:queue:usingBlock: ---
    #[test]
    fn block_observer_returns_opaque_token_and_removes_by_token() {
        let (mut g, mem) = setup();
        let c = center(&mut g, &mem);
        let name = g.ns_string("Evt".into());
        let token = match send(
            &mut g,
            c,
            "addObserverForName:object:queue:usingBlock:",
            [c, 0, name, 0, 0, 0x9999, 0, 0],
            &mem,
        ) {
            Some(StubOutcome::Return(t)) if t != 0 => t,
            other => panic!("block registration failed: {other:?}"),
        };
        let regs = with_state(|st| st.registrations.clone());
        assert_eq!(regs.len(), 1);
        assert_eq!(regs[0].observer, token);
        assert_eq!(regs[0].target, Target::Block(0x9999));
        send(
            &mut g,
            c,
            "removeObserver:",
            [c, 0, token, 0, 0, 0, 0, 0],
            &mem,
        );
        assert_eq!(with_state(|st| st.registrations.len()), 0);
    }

    // --- unsupported path is recorded, not fabricated ---
    #[test]
    fn block_delivery_is_reported_not_faked() {
        let (mut g, mem) = setup();
        let c = center(&mut g, &mem);
        let name = g.ns_string("Evt".into());
        send(
            &mut g,
            c,
            "addObserverForName:object:queue:usingBlock:",
            [c, 0, name, 0, 0, 0x9999, 0, 0],
            &mem,
        );
        let out = send(
            &mut g,
            c,
            "postNotificationName:object:",
            [c, 0, name, 0, 0, 0, 0, 0],
            &mem,
        );
        assert_eq!(out, Some(StubOutcome::Return(0)));
        assert!(
            with_state(|st| !st.missing.is_empty()),
            "block delivery must log missing-API"
        );
    }

    #[test]
    fn unknown_class_returns_none() {
        let (mut g, mem) = setup();
        let other = g.objc.alloc_object("NSObject");
        assert_eq!(
            send(&mut g, other, "name", [other, 0, 0, 0, 0, 0, 0, 0], &mem),
            None
        );
    }
}
