//! Single-pointer UIKit touch delivery; the caller owns the guest thread.
use super::*;
use std::collections::HashSet;
use wineglass_runtime::stubs::StubArgs;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GuestTouchPhase {
    Began,
    Moved,
    Ended,
    Cancelled,
}

impl GuestTouchPhase {
    fn selector(self) -> &'static str {
        match self {
            Self::Began => "touchesBegan:withEvent:",
            Self::Moved => "touchesMoved:withEvent:",
            Self::Ended => "touchesEnded:withEvent:",
            Self::Cancelled => "touchesCancelled:withEvent:",
        }
    }

    fn uikit(self) -> u64 {
        match self {
            Self::Began => 0,
            Self::Moved => 1,
            Self::Ended => 3,
            Self::Cancelled => 4,
        }
    }

    fn is_terminal(self) -> bool {
        matches!(self, Self::Ended | Self::Cancelled)
    }
}

/// A host pointer sample, in UIKit window points (top-left origin).
#[derive(Clone, Copy, Debug)]
pub struct GuestTouch {
    pub phase: GuestTouchPhase,
    pub x: f64,
    pub y: f64,
    /// Monotonic seconds from the guest launch clock.
    pub timestamp: f64,
}

/// Pass these four integer arguments to the guest IMP on the guest worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GuestTouchCall {
    pub imp: u64,
    pub args: [u64; 4],
}

#[derive(Clone, Copy, Debug)]
struct Handles {
    touch: u64,
    event: u64,
    set: u64,
    array: u64,
}

#[derive(Clone, Copy, Debug)]
struct Gesture {
    window: u64,
    view: u64,
    view_origin: (f64, f64),
    phase: GuestTouchPhase,
    current: (f64, f64),
    previous: (f64, f64),
    timestamp: f64,
}

#[derive(Clone, Debug, Default)]
pub(super) struct TouchState {
    // One slot for the single-pointer bridge. Reusing these host-only objects
    // bounds registry storage; their payloads exist only during a gesture.
    handles: Option<Handles>,
    active: Option<Gesture>,
}

const MAX_VIEW_DEPTH: usize = 32;

fn origin_of(
    g: &FrameworkState,
    view: u64,
    target: u64,
    origin: (f64, f64),
    depth: usize,
    visited: &mut HashSet<u64>,
) -> Option<(f64, f64)> {
    if depth >= MAX_VIEW_DEPTH || !visited.insert(view) {
        return None;
    }
    if view == target {
        return Some(origin);
    }
    for &child in &g.views.get(&view)?.subviews {
        if let Some(frame) = g.views.get(&child).map(|child| child.frame) {
            let at = (origin.0 + f64::from(frame.x), origin.1 + f64::from(frame.y));
            if let Some(found) = origin_of(g, child, target, at, depth + 1, visited) {
                return Some(found);
            }
        }
    }
    None
}

fn hit_target(
    g: &FrameworkState,
    view: u64,
    origin: (f64, f64),
    point: (f64, f64),
    depth: usize,
    visited: &mut HashSet<u64>,
) -> Option<(u64, (f64, f64))> {
    if depth >= MAX_VIEW_DEPTH || !visited.insert(view) {
        return None;
    }
    let state = g.views.get(&view)?;
    let (x, y) = (point.0 - origin.0, point.1 - origin.1);
    if !(x >= 0.0
        && y >= 0.0
        && x < f64::from(state.frame.width)
        && y < f64::from(state.frame.height))
    {
        return None;
    }
    for &child in state.subviews.iter().rev() {
        if let Some(frame) = g.views.get(&child).map(|child| child.frame) {
            let at = (origin.0 + f64::from(frame.x), origin.1 + f64::from(frame.y));
            if let Some(found) = hit_target(g, child, at, point, depth + 1, visited) {
                return Some(found);
            }
        }
    }
    let class = g.objc.object_class(view)?;
    [
        GuestTouchPhase::Began,
        GuestTouchPhase::Moved,
        GuestTouchPhase::Ended,
        GuestTouchPhase::Cancelled,
    ]
    .into_iter()
    .any(|phase| g.objc.lookup_guest_imp(class, phase.selector()).is_some())
    .then_some((view, origin))
}

impl FrameworkState {
    /// Update the active gesture and resolve the real guest implementation.
    /// Drop the FrameworkState lock before entering the guest. Always follow
    /// with finish_touch even if there is no IMP or guest execution errors.
    pub fn prepare_touch(&mut self, input: GuestTouch) -> Option<GuestTouchCall> {
        let point = (input.x, input.y);
        if input.phase == GuestTouchPhase::Began {
            if self.touch.active.is_some() || !input.x.is_finite() || !input.y.is_finite() {
                return None;
            }
            let window = self.key_window?;
            let (w, h) = self.screen();
            if !(input.x >= 0.0
                && input.y >= 0.0
                && input.x < f64::from(w)
                && input.y < f64::from(h))
            {
                return None;
            }
            let (view, view_origin) =
                hit_target(self, window, (0.0, 0.0), point, 0, &mut HashSet::new())?;
            let handles = *self.touch.handles.get_or_insert_with(|| Handles {
                touch: self.objc.alloc_object("UITouch"),
                event: self.objc.alloc_object("UIEvent"),
                set: self.objc.alloc_object("NSSet"),
                array: self.objc.alloc_object("NSArray"),
            });
            self.arrays.insert(handles.set, vec![handles.touch]);
            self.arrays.insert(handles.array, vec![handles.touch]);
            self.touch.active = Some(Gesture {
                window,
                view,
                view_origin,
                phase: input.phase,
                current: point,
                previous: point,
                timestamp: if input.timestamp.is_finite() {
                    input.timestamp.max(0.0)
                } else {
                    0.0
                },
            });
        } else {
            let gesture = self.touch.active.as_mut()?;
            if gesture.phase.is_terminal() {
                return None;
            }
            gesture.phase = input.phase;
            gesture.previous = gesture.current;
            // A cancelled touch keeps its last real location.
            if input.phase != GuestTouchPhase::Cancelled
                && input.x.is_finite()
                && input.y.is_finite()
            {
                gesture.current = point;
            }
            if input.timestamp.is_finite() {
                gesture.timestamp = gesture.timestamp.max(input.timestamp);
            }
        }
        let gesture = self.touch.active?;
        let handles = self.touch.handles?;
        let class = self.objc.object_class(gesture.view)?;
        let imp = self
            .objc
            .lookup_guest_imp(class, gesture.phase.selector())?;
        let selector = self.objc.intern_selector(gesture.phase.selector());
        Some(GuestTouchCall {
            imp,
            args: [gesture.view, selector, handles.set, handles.event],
        })
    }

    /// Keep terminal touch data alive until after the guest's last callback.
    pub fn finish_touch(&mut self) {
        if self
            .touch
            .active
            .is_some_and(|gesture| gesture.phase.is_terminal())
        {
            self.touch.active = None;
            if let Some(handles) = self.touch.handles {
                self.arrays.remove(&handles.set);
                self.arrays.remove(&handles.array);
            }
        }
    }
}

pub(super) fn trace_is_active(g: &FrameworkState) -> bool {
    g.touch.active.is_some() && std::env::var_os("WINEGLASS_TOUCH_TRACE").is_some()
}

fn return_point(x: f64, y: f64) -> StubOutcome {
    // CGPoint is a homogeneous floating aggregate on AArch64: d0/d1, not x0/x1.
    StubOutcome::ReturnRect([x.to_bits(), y.to_bits(), 0, 0])
}

pub(super) fn instance_message(
    g: &mut FrameworkState,
    receiver: u64,
    name: &str,
    a: &StubArgs,
    _mem: &GuestMemory,
) -> Option<StubOutcome> {
    let handles = g.touch.handles?;
    let gesture = match g.touch.active {
        Some(gesture) => gesture,
        None if (receiver == handles.set || receiver == handles.array) && name == "count" => {
            return Some(StubOutcome::Return(0));
        }
        None => return None,
    };
    if receiver == handles.set {
        return match name {
            "anyObject" => Some(StubOutcome::Return(handles.touch)),
            "allObjects" => Some(StubOutcome::Return(handles.array)),
            "containsObject:" => Some(StubOutcome::Return(u64::from(a.args[2] == handles.touch))),
            // Count and NSFastEnumeration use the common array-backed handler.
            _ => None,
        };
    }
    if receiver == handles.event {
        return match name {
            "allTouches" => Some(StubOutcome::Return(handles.set)),
            "touchesForView:" => Some(StubOutcome::Return(if a.args[2] == gesture.view {
                handles.set
            } else {
                0
            })),
            "touchesForWindow:" => Some(StubOutcome::Return(if a.args[2] == gesture.window {
                handles.set
            } else {
                0
            })),
            "type" | "subtype" => Some(StubOutcome::Return(0)),
            "timestamp" => Some(StubOutcome::ReturnFloat(gesture.timestamp.to_bits())),
            _ => None,
        };
    }
    if receiver != handles.touch {
        return None;
    }
    match name {
        "view" => Some(StubOutcome::Return(gesture.view)),
        "window" => Some(StubOutcome::Return(gesture.window)),
        "phase" => Some(StubOutcome::Return(gesture.phase.uikit())),
        "tapCount" => Some(StubOutcome::Return(1)),
        "timestamp" => Some(StubOutcome::ReturnFloat(gesture.timestamp.to_bits())),
        "locationInView:" | "previousLocationInView:" => {
            let (x, y) = if name == "locationInView:" {
                gesture.current
            } else {
                gesture.previous
            };
            let view = a.args[2];
            let origin = if view == 0 {
                (0.0, 0.0)
            } else {
                origin_of(g, gesture.window, view, (0.0, 0.0), 0, &mut HashSet::new()).unwrap_or(
                    if view == gesture.view {
                        gesture.view_origin
                    } else {
                        (0.0, 0.0)
                    },
                )
            };
            if trace_is_active(g) {
                eprintln!("[wineglass:touch-probe] {name} phase={:?} view={view:#x} window=({x:.2},{y:.2}) local=({:.2},{:.2}) time={:.6}",
                    gesture.phase, x - origin.0, y - origin.1, gesture.timestamp);
            }
            Some(return_point(x - origin.0, y - origin.1))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wineglass_runtime::{CpuState, Machine, StubRegistry};

    #[test]
    fn touch_executes_guest_imp_with_stable_objects_and_window_relative_coordinates() {
        let state = Arc::new(Mutex::new(FrameworkState::new()));
        let mut stubs = StubRegistry::with_builtins();
        install_framework_stubs(&mut stubs, state.clone());
        let target = 0x1100;
        let imp = 0x1800;
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x1000);
        // str x2,[x0,#8]; str x3,[x0,#16]; ret
        for (i, code) in [0xf900_0402, 0xf900_0803, 0xd65f_03c0]
            .into_iter()
            .enumerate()
        {
            mem.write_u32(imp + i as u64 * 4, code).unwrap();
        }
        let (window, any, prior, phase, all) = {
            let mut g = state.lock().unwrap();
            let window = g.objc.alloc_object("UIWindow");
            let class = g
                .objc
                .register_class("FixtureTouchView", Some("UIView"), vec![]);
            g.objc.alloc_object_at(target, "FixtureTouchView");
            g.key_window = Some(window);
            g.ensure_view(window).unwrap().subviews.push(target);
            g.ensure_view(target).unwrap().frame = Rect {
                x: 10.0,
                y: 20.0,
                width: 120.0,
                height: 100.0,
            };
            for phase in [
                GuestTouchPhase::Began,
                GuestTouchPhase::Moved,
                GuestTouchPhase::Ended,
            ] {
                let sel = g.objc.intern_selector(phase.selector());
                assert!(g.objc.add_method(class, sel, imp));
            }
            (
                window,
                g.objc.intern_selector("anyObject"),
                g.objc.intern_selector("previousLocationInView:"),
                g.objc.intern_selector("phase"),
                g.objc.intern_selector("allTouches"),
            )
        };
        let mut machine = Machine::new(CpuState::default(), mem, stubs, vec![]);
        let sample = |phase, x, y| GuestTouch {
            phase,
            x,
            y,
            timestamp: 2.0,
        };
        assert!(state
            .lock()
            .unwrap()
            .prepare_touch(sample(GuestTouchPhase::Began, -1.0, 0.0))
            .is_none());
        let beg = state
            .lock()
            .unwrap()
            .prepare_touch(sample(GuestTouchPhase::Began, 15.0, 27.0))
            .unwrap();
        machine.call_guest(beg.imp, &beg.args, &[], 12).unwrap();
        let set = machine.memory.read_u64(target + 8).unwrap();
        let event = machine.memory.read_u64(target + 16).unwrap();
        assert_eq!((set, event), (beg.args[2], beg.args[3]));
        let mut send = |obj, sel, arg| {
            machine.stubs.dispatch(
                "objc_msgSend",
                [obj, sel, arg, 0, 0, 0, 0, 0],
                0,
                0,
                0,
                &mut machine.memory,
            )
        };
        let Some(StubOutcome::Return(touch)) = send(set, any, 0) else {
            panic!("no UITouch")
        };
        assert_ne!(touch, 0);
        assert_eq!(send(event, all, 0), Some(StubOutcome::Return(set)));
        assert_eq!(send(touch, prior, target), Some(return_point(5.0, 7.0)));
        let moved = state
            .lock()
            .unwrap()
            .prepare_touch(sample(GuestTouchPhase::Moved, 27.0, 42.0))
            .unwrap();
        assert_eq!(
            (moved.args[0], moved.args[2], moved.args[3]),
            (target, set, event)
        );
        assert_eq!(send(touch, prior, window), Some(return_point(15.0, 27.0)));
        let ended = state
            .lock()
            .unwrap()
            .prepare_touch(sample(GuestTouchPhase::Ended, 1000.0, 1000.0))
            .unwrap();
        assert_eq!((ended.args[0], ended.args[2]), (target, set));
        assert_eq!(send(touch, phase, 0), Some(StubOutcome::Return(3)));
        let mut g = state.lock().unwrap();
        let array = g.touch.handles.unwrap().array;
        g.finish_touch();
        assert!(g.touch.active.is_none());
        assert!(!g.arrays.contains_key(&set) && !g.arrays.contains_key(&array));
        assert!(g
            .prepare_touch(sample(GuestTouchPhase::Moved, 0.0, 0.0))
            .is_none());
    }

    #[test]
    fn cancel_keeps_location_ends_gesture_and_blocks_stale_moves() {
        let mut g = FrameworkState::new();
        let window = g.objc.alloc_object("UIWindow");
        let class = g.objc.register_class("CancelView", Some("UIView"), vec![]);
        g.objc.alloc_object_at(0x2100, "CancelView");
        g.key_window = Some(window);
        g.ensure_view(window).unwrap().subviews.push(0x2100);
        g.ensure_view(0x2100).unwrap().frame = Rect {
            x: 10.0,
            y: 20.0,
            width: 120.0,
            height: 100.0,
        };
        for p in [GuestTouchPhase::Began, GuestTouchPhase::Cancelled] {
            let sel = g.objc.intern_selector(p.selector());
            assert!(g.objc.add_method(class, sel, 0x2800));
        }
        let s = |phase, x, y| GuestTouch {
            phase,
            x,
            y,
            timestamp: 1.0,
        };
        assert!(g
            .prepare_touch(s(GuestTouchPhase::Began, 15.0, 27.0))
            .is_some());
        // second Began while active is ignored (second finger)
        assert!(g
            .prepare_touch(s(GuestTouchPhase::Began, 60.0, 60.0))
            .is_none());
        let c = g
            .prepare_touch(s(GuestTouchPhase::Cancelled, 999.0, 999.0))
            .unwrap();
        assert_eq!(c.args[0], 0x2100);
        assert_eq!(g.touch.active.unwrap().current, (15.0, 27.0));
        assert_eq!(g.touch.active.unwrap().phase.uikit(), 4);
        assert!(g
            .prepare_touch(s(GuestTouchPhase::Moved, 1.0, 1.0))
            .is_none());
        g.finish_touch();
        assert!(g.touch.active.is_none());
        assert!(g
            .prepare_touch(s(GuestTouchPhase::Began, 15.0, 27.0))
            .is_some());
    }
}
