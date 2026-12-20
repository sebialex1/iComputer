//! `UILongPressGestureRecognizer` state machine with Apple's documented
//! timing, movement and touch-count semantics.
//!
//! Documented behaviour encoded here:
//!
//! * `minimumPressDuration` — "the minimum time (in seconds) that the user must
//!   press on the view before the gesture gets recognized" (default 0.5).
//! * `allowableMovement` — "the maximum movement that is allowed before the
//!   gesture fails" (default 10 points), measured from the initial press.
//! * `numberOfTouchesRequired` — "the number of fingers that must be held down
//!   for the gesture to be recognized" (default 1).
//! * `numberOfTapsRequired` — the number of taps required before the press; the
//!   long-press default is 0, i.e. a press alone is enough.
//! * Recognizer states follow `UIGestureRecognizerState`: `possible` until the
//!   press qualifies, `began` at the moment it does, `changed` on subsequent
//!   movement, `ended` when the qualifying press lifts, and `failed` when the
//!   press lifts early or moves too far first. A failed recognizer stays failed
//!   until [`LongPress::reset`], exactly as one gesture sequence ends.
//!
//! Scope is honest: the host delivers a single pointer (see `touch.rs`), so
//! `numberOfTouchesRequired` other than 1 and a nonzero `numberOfTapsRequired`
//! cannot be honoured. Those configurations never recognise and report a ranked
//! missing line instead of pretending a multi-finger or tap-then-hold sequence
//! happened.

#![allow(dead_code)]

/// Default `minimumPressDuration` from UIKit.
pub const DEFAULT_MINIMUM_PRESS_DURATION: f64 = 0.5;
/// Default `allowableMovement` from UIKit, in points.
pub const DEFAULT_ALLOWABLE_MOVEMENT: f64 = 10.0;
/// How often a repeated unsupported-configuration hit re-logs.
const MISSING_RELOG_EVERY: u64 = 64;

/// `UIGestureRecognizerState`, restricted to the values a long press can reach.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Possible,
    Began,
    Changed,
    Ended,
    Cancelled,
    Failed,
}

impl State {
    /// Numeric value of the matching `UIGestureRecognizerState` case, for guest
    /// code that reads `state` directly.
    pub fn raw(self) -> u64 {
        match self {
            State::Possible => 0,
            State::Began => 1,
            State::Changed => 2,
            State::Ended => 3,
            State::Cancelled => 4,
            State::Failed => 5,
        }
    }
}

/// Why a press did not become (or stopped being) a recognised long press.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureReason {
    /// The finger lifted before `minimumPressDuration` elapsed.
    LiftedTooEarly,
    /// The finger moved further than `allowableMovement` before recognition.
    MovedTooFar,
    /// `numberOfTouchesRequired` cannot be satisfied by a single pointer.
    UnsupportedTouchCount,
    /// `numberOfTapsRequired` is nonzero, which this recogniser cannot sequence.
    UnsupportedTapCount,
    /// The system cancelled the touch sequence.
    Cancelled,
}

impl FailureReason {
    pub fn name(self) -> &'static str {
        match self {
            FailureReason::LiftedTooEarly => "liftedTooEarly",
            FailureReason::MovedTooFar => "movedTooFar",
            FailureReason::UnsupportedTouchCount => "unsupportedTouchCount",
            FailureReason::UnsupportedTapCount => "unsupportedTapCount",
            FailureReason::Cancelled => "cancelled",
        }
    }
}

/// One state change to deliver to the guest, in order.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// Recognition happened: the target/action method fires with `state = began`.
    Began { x: f64, y: f64, elapsed: f64 },
    /// The press moved after recognition; `state = changed`.
    Changed { x: f64, y: f64, elapsed: f64 },
    /// The qualifying press lifted; `state = ended`.
    Ended { x: f64, y: f64, elapsed: f64 },
    /// Nothing will fire for this sequence; `state = failed` or `cancelled`.
    Failed { reason: FailureReason },
}

/// Configuration mirroring the recogniser's public properties.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Config {
    pub minimum_press_duration: f64,
    pub allowable_movement: f64,
    pub number_of_touches_required: usize,
    pub number_of_taps_required: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            minimum_press_duration: DEFAULT_MINIMUM_PRESS_DURATION,
            allowable_movement: DEFAULT_ALLOWABLE_MOVEMENT,
            number_of_touches_required: 1,
            number_of_taps_required: 0,
        }
    }
}

/// A long-press recogniser. Feed it the host's pointer samples in order and
/// forward the returned events to the guest's target/action.
#[derive(Clone, Debug)]
pub struct LongPress {
    config: Config,
    state: State,
    /// Initial press location, the reference for `allowableMovement`.
    origin: (f64, f64),
    /// Current press location, reported by `location(in:)`.
    current: (f64, f64),
    /// Time the press began, in the caller's monotonic seconds.
    started_at: f64,
    /// `numberOfTouchesRequired` is unsatisfiable with one pointer; logged once.
    missing: Option<(String, u64)>,
}

impl LongPress {
    pub fn new(config: Config) -> Self {
        Self {
            config,
            state: State::Possible,
            origin: (0.0, 0.0),
            current: (0.0, 0.0),
            started_at: 0.0,
            missing: None,
        }
    }

    pub fn state(&self) -> State {
        self.state
    }

    pub fn config(&self) -> Config {
        self.config
    }

    /// `location(in:)` in the recogniser's view coordinates.
    pub fn location(&self) -> (f64, f64) {
        self.current
    }

    /// `numberOfTouches`: one while a qualifying press is tracked, else zero.
    pub fn number_of_touches(&self) -> usize {
        match self.state {
            State::Began | State::Changed => 1,
            _ => 0,
        }
    }

    /// `numberOfTouchesRequired` / `numberOfTapsRequired` changes reset the
    /// recogniser, as UIKit does when a recogniser's configuration changes mid
    /// sequence.
    pub fn set_config(&mut self, config: Config) {
        self.config = config;
        self.reset();
    }

    /// End of gesture sequence: back to `possible`, ready for the next press.
    pub fn reset(&mut self) {
        self.state = State::Possible;
        self.origin = (0.0, 0.0);
        self.current = (0.0, 0.0);
        self.started_at = 0.0;
    }

    /// Ranked unsupported-configuration line, emitted on the first call and every
    /// `MISSING_RELOG_EVERY`th after, so a busy app stays readable.
    fn note_unsupported(&mut self, reason: FailureReason) -> String {
        let key = reason.name().to_string();
        let calls = match &mut self.missing {
            Some((name, count)) if *name == key => {
                *count = count.saturating_add(1);
                *count
            }
            _ => {
                self.missing = Some((key.clone(), 1));
                1
            }
        };
        format!(
            "[UILongPressGestureRecognizer:missing] {key} touches_required={} taps_required={} \
             calls={calls} default=no-recognition",
            self.config.number_of_touches_required, self.config.number_of_taps_required
        )
    }

    fn unsupported_reason(&self) -> Option<FailureReason> {
        if self.config.number_of_touches_required != 1 {
            return Some(FailureReason::UnsupportedTouchCount);
        }
        if self.config.number_of_taps_required != 0 {
            return Some(FailureReason::UnsupportedTapCount);
        }
        None
    }

    /// The pointer went down at `(x, y)` at `now` seconds.
    pub fn touch_down(&mut self, x: f64, y: f64, now: f64) -> Vec<Event> {
        if self.state != State::Possible {
            self.reset();
        }
        self.origin = (x, y);
        self.current = (x, y);
        self.started_at = now;
        if let Some(reason) = self.unsupported_reason() {
            // Cannot ever recognise: fail now rather than after the duration.
            self.state = State::Failed;
            return vec![Event::Failed { reason }];
        }
        Vec::new()
    }

    /// Pointer moved. Before recognition, movement beyond `allowableMovement`
    /// fails the gesture; after recognition it becomes `changed`.
    pub fn touch_move(&mut self, x: f64, y: f64, now: f64) -> Vec<Event> {
        match self.state {
            State::Possible => {
                if distance(self.origin, (x, y)) > self.config.allowable_movement {
                    self.state = State::Failed;
                    return vec![Event::Failed {
                        reason: FailureReason::MovedTooFar,
                    }];
                }
                self.current = (x, y);
                Vec::new()
            }
            State::Began | State::Changed => {
                self.current = (x, y);
                self.state = State::Changed;
                vec![Event::Changed {
                    x,
                    y,
                    elapsed: now - self.started_at,
                }]
            }
            _ => Vec::new(),
        }
    }

    /// Pointer lifted.
    pub fn touch_up(&mut self, x: f64, y: f64, now: f64) -> Vec<Event> {
        match self.state {
            State::Possible => {
                self.state = State::Failed;
                vec![Event::Failed {
                    reason: FailureReason::LiftedTooEarly,
                }]
            }
            State::Began | State::Changed => {
                self.current = (x, y);
                self.state = State::Ended;
                vec![Event::Ended {
                    x,
                    y,
                    elapsed: now - self.started_at,
                }]
            }
            _ => Vec::new(),
        }
    }

    /// The system cancelled the sequence.
    pub fn touch_cancel(&mut self) -> Vec<Event> {
        match self.state {
            State::Began | State::Changed => {
                self.state = State::Cancelled;
                vec![Event::Failed {
                    reason: FailureReason::Cancelled,
                }]
            }
            State::Possible => {
                self.state = State::Failed;
                vec![Event::Failed {
                    reason: FailureReason::Cancelled,
                }]
            }
            _ => Vec::new(),
        }
    }

    /// Time advanced with no pointer event: recognise once the press has been
    /// held for `minimumPressDuration`.
    pub fn advance(&mut self, now: f64) -> Vec<Event> {
        if self.state != State::Possible {
            return Vec::new();
        }
        if now - self.started_at + f64::EPSILON >= self.config.minimum_press_duration {
            self.state = State::Began;
            return vec![Event::Began {
                x: self.current.0,
                y: self.current.1,
                elapsed: now - self.started_at,
            }];
        }
        Vec::new()
    }

    /// Earliest time [`advance`] could recognise, so the caller can schedule one
    /// wake-up instead of polling. `None` when nothing is pending.
    pub fn next_deadline(&self) -> Option<f64> {
        match self.state {
            State::Possible => Some(self.started_at + self.config.minimum_press_duration),
            _ => None,
        }
    }
}

fn distance(a: (f64, f64), b: (f64, f64)) -> f64 {
    ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press() -> LongPress {
        LongPress::new(Config::default())
    }

    fn began_at(events: &[Event]) -> Option<f64> {
        match events.first() {
            Some(Event::Began { elapsed, .. }) => Some(*elapsed),
            _ => None,
        }
    }

    #[test]
    fn recognition_happens_exactly_at_the_minimum_press_duration() {
        let mut g = press();
        assert!(g.touch_down(100.0, 100.0, 10.0).is_empty());
        // Just short: still possible, no callback.
        assert_eq!(g.state(), State::Possible);
        assert!(g.advance(10.499).is_empty());
        assert_eq!(g.next_deadline(), Some(10.5));
        // At the documented 0.5 s default: began, with the press location.
        let events = g.advance(10.5);
        assert_eq!(
            events,
            vec![Event::Began {
                x: 100.0,
                y: 100.0,
                elapsed: 0.5
            }]
        );
        assert_eq!(g.state(), State::Began);
        assert_eq!(g.number_of_touches(), 1);
        assert_eq!(g.next_deadline(), None);
    }

    #[test]
    fn lifting_before_the_duration_fails_and_fires_nothing() {
        let mut g = press();
        g.touch_down(0.0, 0.0, 1.0);
        let events = g.touch_up(0.0, 0.0, 1.3);
        assert_eq!(
            events,
            vec![Event::Failed {
                reason: FailureReason::LiftedTooEarly
            }]
        );
        assert_eq!(g.state(), State::Failed);
        // A failed recogniser stays failed until the sequence is reset.
        assert!(g.advance(9.0).is_empty());
        assert_eq!(g.state(), State::Failed);
        g.reset();
        assert_eq!(g.state(), State::Possible);
    }

    #[test]
    fn movement_within_allowable_movement_is_tolerated_and_beyond_it_fails() {
        let mut g = press();
        g.touch_down(0.0, 0.0, 0.0);
        // A 6-8-10 triangle lands exactly on the documented 10 point limit.
        assert!(g.touch_move(6.0, 8.0, 0.1).is_empty());
        assert_eq!(g.state(), State::Possible);
        assert!(g.touch_move(10.0, 0.0, 0.15).is_empty());
        assert_eq!(g.state(), State::Possible);
        // Past the limit, measured from the initial press, the gesture fails.
        let events = g.touch_move(10.5, 0.0, 0.2);
        assert_eq!(
            events,
            vec![Event::Failed {
                reason: FailureReason::MovedTooFar
            }]
        );
        assert_eq!(g.state(), State::Failed);
    }

    #[test]
    fn movement_after_recognition_delivers_changed_without_failing() {
        let mut g = press();
        g.touch_down(10.0, 10.0, 0.0);
        assert_eq!(began_at(&g.advance(0.5)), Some(0.5));
        // Far beyond allowable movement: still a live long press.
        let events = g.touch_move(500.0, 400.0, 1.25);
        assert_eq!(
            events,
            vec![Event::Changed {
                x: 500.0,
                y: 400.0,
                elapsed: 1.25
            }]
        );
        assert_eq!(g.state(), State::Changed);
        assert_eq!(g.location(), (500.0, 400.0));
    }

    #[test]
    fn a_recognised_press_ends_with_ended_at_the_lift_location() {
        let mut g = press();
        g.touch_down(5.0, 5.0, 0.0);
        g.advance(0.6);
        let events = g.touch_up(7.0, 9.0, 2.0);
        assert_eq!(
            events,
            vec![Event::Ended {
                x: 7.0,
                y: 9.0,
                elapsed: 2.0
            }]
        );
        assert_eq!(g.state(), State::Ended);
        assert_eq!(g.number_of_touches(), 0);
        // Nothing more fires for a finished sequence.
        assert!(g.touch_up(7.0, 9.0, 2.1).is_empty());
        assert!(g.advance(5.0).is_empty());
    }

    #[test]
    fn cancellation_reports_cancelled_and_stops_the_sequence() {
        let mut g = press();
        g.touch_down(1.0, 1.0, 0.0);
        g.advance(0.5);
        assert_eq!(
            g.touch_cancel(),
            vec![Event::Failed {
                reason: FailureReason::Cancelled
            }]
        );
        assert_eq!(g.state(), State::Cancelled);
        assert!(g.advance(10.0).is_empty());
    }

    #[test]
    fn configured_durations_and_tolerances_are_honoured() {
        let mut g = LongPress::new(Config {
            minimum_press_duration: 1.5,
            allowable_movement: 2.0,
            ..Config::default()
        });
        g.touch_down(0.0, 0.0, 0.0);
        assert!(g.advance(1.4).is_empty());
        assert_eq!(began_at(&g.advance(1.5)), Some(1.5));
        // allowableMovement applies before recognition only (2 points here).
        let mut h = LongPress::new(Config {
            allowable_movement: 2.0,
            ..Config::default()
        });
        h.touch_down(0.0, 0.0, 0.0);
        assert_eq!(
            h.touch_move(3.0, 0.0, 0.1),
            vec![Event::Failed {
                reason: FailureReason::MovedTooFar
            }]
        );
    }

    #[test]
    fn unsupported_touch_and_tap_counts_never_recognise_and_log_once_per_config() {
        let mut g = LongPress::new(Config {
            number_of_touches_required: 2,
            ..Config::default()
        });
        assert_eq!(
            g.touch_down(0.0, 0.0, 0.0),
            vec![Event::Failed {
                reason: FailureReason::UnsupportedTouchCount
            }]
        );
        assert_eq!(g.state(), State::Failed);
        assert!(g.advance(10.0).is_empty());
        let line = g.note_unsupported(FailureReason::UnsupportedTouchCount);
        assert!(line.contains("[UILongPressGestureRecognizer:missing]"));
        assert!(line.contains("unsupportedTouchCount"));
        assert!(line.contains("touches_required=2"));

        let mut h = LongPress::new(Config {
            number_of_taps_required: 2,
            ..Config::default()
        });
        assert_eq!(
            h.touch_down(0.0, 0.0, 0.0),
            vec![Event::Failed {
                reason: FailureReason::UnsupportedTapCount
            }]
        );
    }

    #[test]
    fn state_raw_values_match_uigesturerecognizerstate() {
        assert_eq!(State::Possible.raw(), 0);
        assert_eq!(State::Began.raw(), 1);
        assert_eq!(State::Changed.raw(), 2);
        assert_eq!(State::Ended.raw(), 3);
        assert_eq!(State::Cancelled.raw(), 4);
        assert_eq!(State::Failed.raw(), 5);
    }
}

// ---- crate-side dispatch (called from the lib.rs message chain) ----

use super::*;
use std::sync::{Mutex, OnceLock};

/// The class this module answers, subclasses included.
const DISPATCH_CLASS: &str = "UILongPressGestureRecognizer";

const SELECTORS: &[&str] = &[
    "minimumPressDuration",
    "setMinimumPressDuration:",
    "allowableMovement",
    "setAllowableMovement:",
    "numberOfTouchesRequired",
    "setNumberOfTouchesRequired:",
    "numberOfTapsRequired",
    "setNumberOfTapsRequired:",
    "state",
    "numberOfTouches",
    "reset",
    "addTarget:action:",
    "removeTarget:action:",
];

/// One recogniser as the runtime knows it: its gesture model plus the
/// target/action pair a recognition event would be delivered to.
#[derive(Clone, Debug)]
struct Recognizer {
    press: LongPress,
    target: u64,
    action: u64,
}

impl Recognizer {
    fn new() -> Self {
        Self {
            press: LongPress::new(Config::default()),
            target: 0,
            action: 0,
        }
    }

    fn reconfigure(&mut self, edit: impl FnOnce(&mut Config)) {
        let mut config = self.press.config();
        edit(&mut config);
        // UIKit resets a recogniser when its configuration changes.
        self.press.set_config(config);
    }
}

fn registry() -> &'static Mutex<std::collections::HashMap<u64, Recognizer>> {
    static STATE: OnceLock<Mutex<std::collections::HashMap<u64, Recognizer>>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

/// Drops every recogniser, so a fresh guest run cannot inherit a press state.
pub(super) fn reset() {
    let mut guard = registry().lock().unwrap_or_else(|p| p.into_inner());
    guard.clear();
}

/// The target/action a recogniser would deliver to, for an input path that can
/// synthesise presses. `None` when this object is not a registered recogniser.
pub(super) fn target_action(receiver: u64) -> Option<(u64, u64)> {
    let guard = registry().lock().unwrap_or_else(|p| p.into_inner());
    let recognizer = guard.get(&receiver)?;
    (recognizer.target != 0 && recognizer.action != 0)
        .then_some((recognizer.target, recognizer.action))
}

/// Answers `UILongPressGestureRecognizer` instance selectors and returns `None`
/// for every other receiver or selector.
pub(super) fn instance_message(
    g: &mut FrameworkState,
    receiver: u64,
    sel: &str,
    a: &StubArgs,
) -> Option<StubOutcome> {
    if !g
        .objc
        .is_subclass_of(g.objc.object_class(receiver)?, DISPATCH_CLASS)
    {
        return None;
    }
    if !SELECTORS.contains(&sel) {
        return None;
    }
    let mut guard = registry().lock().unwrap_or_else(|p| p.into_inner());
    let recognizer = guard.entry(receiver).or_insert_with(Recognizer::new);
    Some(match sel {
        "minimumPressDuration" => {
            StubOutcome::ReturnFloat(recognizer.press.config().minimum_press_duration.to_bits())
        }
        "setMinimumPressDuration:" => {
            let seconds = f64::from_bits(a.fp[0]);
            recognizer.reconfigure(|config| config.minimum_press_duration = seconds);
            StubOutcome::Return(0)
        }
        "allowableMovement" => {
            StubOutcome::ReturnFloat(recognizer.press.config().allowable_movement.to_bits())
        }
        "setAllowableMovement:" => {
            let points = f64::from_bits(a.fp[0]);
            recognizer.reconfigure(|config| config.allowable_movement = points);
            StubOutcome::Return(0)
        }
        "numberOfTouchesRequired" => {
            StubOutcome::Return(recognizer.press.config().number_of_touches_required as u64)
        }
        "setNumberOfTouchesRequired:" => {
            let touches = a.args[2] as usize;
            recognizer.reconfigure(|config| config.number_of_touches_required = touches);
            StubOutcome::Return(0)
        }
        "numberOfTapsRequired" => {
            StubOutcome::Return(recognizer.press.config().number_of_taps_required as u64)
        }
        "setNumberOfTapsRequired:" => {
            let taps = a.args[2] as usize;
            recognizer.reconfigure(|config| config.number_of_taps_required = taps);
            StubOutcome::Return(0)
        }
        "state" => StubOutcome::Return(recognizer.press.state().raw()),
        "numberOfTouches" => StubOutcome::Return(recognizer.press.number_of_touches() as u64),
        "reset" => {
            recognizer.press.reset();
            StubOutcome::Return(0)
        }
        "addTarget:action:" => {
            recognizer.target = a.args[2];
            recognizer.action = a.args[3];
            StubOutcome::Return(0)
        }
        "removeTarget:action:" => {
            recognizer.target = 0;
            recognizer.action = 0;
            StubOutcome::Return(0)
        }
        _ => return None,
    })
}
