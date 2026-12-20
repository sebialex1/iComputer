//! `CABasicAnimation`: documented value and timing behaviour for real guest apps.
//!
//! A `CABasicAnimation` is three things: a property path, two endpoint values,
//! and the `CAMediaTiming` protocol that says when the interpolation happens.
//! This module implements exactly that, as a pure function of time, so the
//! behaviour is checkable without a renderer:
//!
//! * value rules from Apple's `CABasicAnimation` reference — every documented
//!   combination of `fromValue`, `toValue` and `byValue` resolves to an
//!   endpoint pair, with the property's current presentation value standing in
//!   for the endpoint Apple leaves to the target layer (`toValue` alone runs
//!   from the current value, `byValue` and `toValue` start at `toValue -
//!   byValue`); the all-`nil` combination needs the property's *previous*
//!   presentation value, which nothing here tracks, so it is reported instead
//!   of guessed;
//! * the `CAMediaTiming` time mapping — `beginTime`, `speed` and `timeOffset`
//!   produce the animation's local time, `duration` gives one iteration,
//!   `repeatCount`/`repeatDuration` give the active interval, `autoreverses`
//!   runs alternate iterations backwards, and `fillMode` decides whether the
//!   endpoint values are held outside the active interval;
//! * the documented pacing curves as cubic Bézier timing functions, with the
//!   control points Apple publishes for `easeIn` `(0.42,0.0)-(1.0,1.0)`,
//!   `easeOut` `(0.0,0.0)-(0.58,1.0)` and `easeInEaseOut`
//!   `(0.42,0.0)-(0.58,1.0)`; a `nil` timing function is linear pacing.
//!
//! What is *not* here: driving a layer. Nothing in this runtime samples the
//! scene with a time value yet (`to_scene_and_actions` has no time parameter),
//! so an animation added to a layer does not move anything on screen today.
//! That gap is reported, not faked: the module is the behaviour, and the
//! integration seam is `BasicAnimation::sample`, which takes the frame time.
//!
//! The module has no crate dependencies, so its tests run on their own until
//! the orchestrator applies the integration snippet in
//! `docs/android-port-handoff/agents/T139.md`.

/// `CAMediaTiming.repeatCount` uses a very large value for "repeat forever".
pub(super) const INFINITE_REPEAT: f64 = f64::MAX;

// ---------------------------------------------------------------------------
// Timing functions
// ---------------------------------------------------------------------------

/// A documented pacing curve. End points are fixed at (0,0) and (1,1), so a
/// curve is defined by its two control points.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Timing {
    /// `kCAMediaTimingFunctionLinear`: even pacing over the duration.
    Linear,
    /// `kCAMediaTimingFunctionEaseIn`: begins slowly, then speeds up.
    EaseIn,
    /// `kCAMediaTimingFunctionEaseOut`: begins quickly, then slows down.
    EaseOut,
    /// `kCAMediaTimingFunctionEaseInEaseOut`: slow, fast, slow.
    EaseInEaseOut,
    /// `functionWithControlPoints::::`.
    Custom(f64, f64, f64, f64),
}

impl Timing {
    /// Control points for the curve, or `None` when the curve is the identity.
    fn control_points(self) -> Option<(f64, f64, f64, f64)> {
        match self {
            Self::Linear => None,
            Self::EaseIn => Some((0.42, 0.0, 1.0, 1.0)),
            Self::EaseOut => Some((0.0, 0.0, 0.58, 1.0)),
            Self::EaseInEaseOut => Some((0.42, 0.0, 0.58, 1.0)),
            Self::Custom(x1, y1, x2, y2) => Some((x1, y1, x2, y2)),
        }
    }

    /// Map normalized progress in `[0,1]` to the curve's output in `[0,1]`.
    pub(super) fn progress(self, x: f64) -> f64 {
        let x = x.clamp(0.0, 1.0);
        if x == 0.0 || x == 1.0 {
            return x;
        }
        let Some((x1, y1, x2, y2)) = self.control_points() else {
            return x;
        };
        // Cubic Bézier with P0=(0,0), P3=(1,1): solve Bx(u) = x, then read By(u).
        let bezier = |a: f64, b: f64, u: f64| {
            let v = 1.0 - u;
            3.0 * v * v * u * a + 3.0 * v * u * u * b + u * u * u
        };
        let dx = |u: f64| {
            3.0 * (1.0 - u) * (1.0 - u) * x1 + 6.0 * (1.0 - u) * u * (x2 - x1)
                + 3.0 * u * u * (1.0 - x2)
        };
        // Newton's method converges quickly for well-formed curves (x1, x2 in
        // [0,1] keeps Bx monotonic); bisection is the fallback so a hostile
        // custom curve can never loop.
        let mut u = x;
        let mut solved = false;
        for _ in 0..8 {
            let err = bezier(x1, x2, u) - x;
            if err.abs() < 1e-9 {
                solved = true;
                break;
            }
            let slope = dx(u);
            if slope.abs() < 1e-9 {
                break;
            }
            u -= err / slope;
            if !(0.0..=1.0).contains(&u) {
                break;
            }
        }
        if !solved {
            let (mut lo, mut hi) = (0.0_f64, 1.0_f64);
            for _ in 0..40 {
                u = 0.5 * (lo + hi);
                match bezier(x1, x2, u).partial_cmp(&x) {
                    Some(std::cmp::Ordering::Less) => lo = u,
                    Some(std::cmp::Ordering::Greater) => hi = u,
                    _ => break,
                }
            }
        }
        bezier(y1, y2, u).clamp(0.0, 1.0)
    }
}

// ---------------------------------------------------------------------------
// Animation model
// ---------------------------------------------------------------------------

/// `CAMediaTiming.fillMode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FillMode {
    /// `kCAFillModeRemoved` (the default): no value outside the active time.
    Removed,
    /// `kCAFillModeForwards`: hold the final value after the end.
    Forwards,
    /// `kCAFillModeBackwards`: hold the initial value before the start.
    Backwards,
    /// `kCAFillModeBoth`.
    Both,
}

/// Where a sample landed relative to the animation's active interval.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Sample {
    /// Before the active interval and the fill mode holds the start value.
    Before(f64),
    /// Inside the active interval.
    During(f64),
    /// After the active interval and the fill mode holds the end value.
    After(f64),
    /// Outside the active interval with no fill: the animation contributes
    /// nothing and the property keeps its model value.
    Inactive,
    /// The documented interpolation needs state this runtime does not keep
    /// (the property's previous presentation value when all three of
    /// `fromValue`, `toValue` and `byValue` are `nil`). The caller reports it.
    Undefined,
}

impl Sample {
    /// The value the animation contributes, or `None` when it contributes
    /// nothing (outside the active interval without a matching fill mode).
    pub(super) fn value(self) -> Option<f64> {
        match self {
            Self::Before(v) | Self::During(v) | Self::After(v) => Some(v),
            Self::Inactive | Self::Undefined => None,
        }
    }

    pub(super) fn is_during(self) -> bool {
        matches!(self, Self::During(_))
    }
}

/// A `CABasicAnimation`, with the documented defaults of `CAAnimation` and
/// `CAMediaTiming`: `duration` 0, `beginTime` 0, `speed` 1, `timeOffset` 0, no
/// repeats, no autoreverse, `removedOnCompletion` true, linear pacing (a `nil`
/// timing function).
#[derive(Debug, Clone, PartialEq)]
pub(super) struct BasicAnimation {
    pub key_path: Option<String>,
    pub from: Option<f64>,
    pub to: Option<f64>,
    pub by: Option<f64>,
    pub duration: f64,
    pub begin_time: f64,
    pub speed: f64,
    pub time_offset: f64,
    pub repeat_count: f64,
    pub repeat_duration: f64,
    pub autoreverses: bool,
    pub fill_mode: FillMode,
    pub removed_on_completion: bool,
    pub timing: Timing,
    /// Additive/cumulative are accepted but only recorded: both change how the
    /// presentation value is composed with the model value, which needs the
    /// layer that owns the property (integration, not this module's maths).
    pub additive: bool,
    pub cumulative: bool,
}

impl Default for BasicAnimation {
    fn default() -> Self {
        Self {
            key_path: None,
            from: None,
            to: None,
            by: None,
            duration: 0.0,
            begin_time: 0.0,
            speed: 1.0,
            time_offset: 0.0,
            repeat_count: 0.0,
            repeat_duration: 0.0,
            autoreverses: false,
            fill_mode: FillMode::Removed,
            removed_on_completion: true,
            timing: Timing::Linear,
            additive: false,
            cumulative: false,
        }
    }
}

/// The value part of a property setter, already decoded by the caller.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Value<'a> {
    Number(f64),
    Flag(bool),
    Text(&'a str),
}

impl BasicAnimation {
    /// Apply one documented `CABasicAnimation` / `CAAnimation` /
    /// `CAMediaTiming` setter. Returns false for selectors this module does
    /// not model, so the caller can report them instead of dropping them.
    pub(super) fn apply(&mut self, selector: &str, value: Value<'_>) -> bool {
        let num = match value {
            Value::Number(n) => Some(n),
            _ => None,
        };
        let flag = match value {
            Value::Flag(b) => Some(b),
            _ => None,
        };
        match (selector, value) {
            ("initWithKeyPath:", Value::Text(path)) => {
                self.key_path = Some(path.to_owned());
                true
            }
            ("setKeyPath:", Value::Text(path)) => {
                self.key_path = Some(path.to_owned());
                true
            }
            ("setFromValue:", _) => {
                self.from = num;
                true
            }
            ("setToValue:", _) => {
                self.to = num;
                true
            }
            ("setByValue:", _) => {
                self.by = num;
                true
            }
            ("setDuration:", _) => {
                self.duration = num.unwrap_or(0.0).max(0.0);
                true
            }
            ("setBeginTime:", _) => {
                self.begin_time = num.unwrap_or(0.0);
                true
            }
            ("setSpeed:", _) => {
                self.speed = num.unwrap_or(1.0);
                true
            }
            ("setTimeOffset:", _) => {
                self.time_offset = num.unwrap_or(0.0);
                true
            }
            ("setRepeatCount:", _) => {
                self.repeat_count = num.unwrap_or(0.0).max(0.0);
                true
            }
            ("setRepeatDuration:", _) => {
                self.repeat_duration = num.unwrap_or(0.0).max(0.0);
                true
            }
            ("setAutoreverses:", _) => {
                self.autoreverses = flag.unwrap_or(false);
                true
            }
            ("setRemovedOnCompletion:", _) => {
                self.removed_on_completion = flag.unwrap_or(true);
                true
            }
            ("setAdditive:", _) => {
                self.additive = flag.unwrap_or(false);
                true
            }
            ("setCumulative:", _) => {
                self.cumulative = flag.unwrap_or(false);
                true
            }
            ("setFillMode:", Value::Text(mode)) => {
                self.fill_mode = match mode {
                    "forwards" => FillMode::Forwards,
                    "backwards" => FillMode::Backwards,
                    "both" => FillMode::Both,
                    _ => FillMode::Removed,
                };
                true
            }
            _ => false,
        }
    }

    /// Set the pacing curve from a `CAMediaTimingFunction` name, as
    /// `+[CAMediaTimingFunction functionWithName:]` accepts.
    pub(super) fn set_timing_name(&mut self, name: &str) -> bool {
        self.timing = match name {
            "linear" => Timing::Linear,
            "easeIn" => Timing::EaseIn,
            "easeOut" => Timing::EaseOut,
            "easeInEaseOut" | "default" => Timing::EaseInEaseOut,
            _ => return false,
        };
        true
    }

    /// Resolve the interpolation endpoints from the documented combinations of
    /// `fromValue`, `toValue` and `byValue`. `current` is the property's
    /// current presentation value, which stands in for the endpoint Apple
    /// leaves to the target layer.
    ///
    /// Returns `None` for the all-`nil` combination, which interpolates the
    /// property's previous presentation value to its current one: this runtime
    /// keeps no such history, so the caller reports it instead of guessing.
    fn endpoints(&self, current: f64) -> Option<(f64, f64)> {
        Some(match (self.from, self.to, self.by) {
            // Two values are documented; three are not, so `fromValue` and
            // `toValue` win when all three are set.
            (Some(from), Some(to), _) => (from, to),
            (Some(from), None, Some(by)) => (from, from + by),
            (None, Some(to), Some(by)) => (to - by, to),
            // One value: the other endpoint is the property's current value.
            (Some(from), None, None) => (from, current),
            (None, Some(to), None) => (current, to),
            (None, None, Some(by)) => (current, current + by),
            (None, None, None) => return None,
        })
    }

    /// Local time per `CAMediaTiming`: `(t - beginTime) * speed + timeOffset`.
    pub(super) fn local_time(&self, t: f64) -> f64 {
        (t - self.begin_time) * self.speed + self.time_offset
    }

    /// The active interval length: `repeatDuration` when set, else
    /// `duration * repeatCount`, else a single `duration`.
    pub(super) fn active_duration(&self) -> f64 {
        if self.repeat_duration > 0.0 {
            self.repeat_duration
        } else if self.repeat_count > 0.0 {
            self.duration * self.repeat_count
        } else {
            self.duration
        }
    }

    /// Value of the animated property at time `t` (seconds), given the
    /// property's current value for the endpoints Apple leaves to the layer.
    pub(super) fn sample(&self, t: f64, current: f64) -> Sample {
        let Some((from, to)) = self.endpoints(current) else {
            return Sample::Undefined;
        };
        let local = self.local_time(t);
        let active = self.active_duration();
        // Outside the active interval only a matching fill mode contributes a
        // value; otherwise the property keeps its own value.
        if local < 0.0 {
            return if matches!(self.fill_mode, FillMode::Backwards | FillMode::Both) {
                Sample::Before(from)
            } else {
                Sample::Inactive
            };
        }
        if active <= 0.0 || local >= active {
            return if matches!(self.fill_mode, FillMode::Forwards | FillMode::Both) {
                Sample::After(to)
            } else {
                Sample::Inactive
            };
        }
        // Inside the active interval: find the iteration and progress in it.
        let mut progress = if self.duration > 0.0 {
            let iterations = local / self.duration;
            let index = iterations.floor();
            let within = local - index * self.duration;
            let mut fraction = (within / self.duration).clamp(0.0, 1.0);
            // Alternate iterations run backwards when autoreversing.
            if self.autoreverses && (index as i64) % 2 != 0 {
                fraction = 1.0 - fraction;
            }
            fraction
        } else {
            // Zero duration completes immediately, so it is at its end value.
            1.0
        };
        progress = self.timing.progress(progress);
        Sample::During(from + (to - from) * progress)
    }

    /// Whether the animation still contributes at time `t`, i.e. whether the
    /// layer keeps it once `removedOnCompletion` is honoured.
    pub(super) fn is_active(&self, t: f64) -> bool {
        let local = self.local_time(t);
        let active = self.active_duration();
        local >= 0.0 && local < active
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-6
    }

    fn assert_close(actual: f64, expected: f64) {
        assert!(close(actual, expected), "expected {expected}, got {actual}");
    }

    /// Linear 0 -> 100 over one second.
    fn linear_anim() -> BasicAnimation {
        BasicAnimation {
            key_path: Some("opacity".to_owned()),
            from: Some(0.0),
            to: Some(100.0),
            duration: 1.0,
            ..BasicAnimation::default()
        }
    }

    #[test]
    fn linear_interpolates_between_endpoints() {
        let a = linear_anim();
        assert_close(a.sample(0.0, 0.0).value().unwrap(), 0.0);
        assert_close(a.sample(0.25, 0.0).value().unwrap(), 25.0);
        assert_close(a.sample(0.5, 0.0).value().unwrap(), 50.0);
        assert_close(a.sample(0.999, 0.0).value().unwrap(), 99.9);
        // A single non-repeating animation is over at t == duration and has no
        // fill mode, so it contributes nothing afterwards.
        assert_eq!(a.sample(1.0, 0.0), Sample::Inactive);
        assert!(!a.is_active(1.0));
        assert!(a.is_active(0.5));
    }

    #[test]
    fn by_value_supplies_the_delta_and_to_value_wins() {
        let by = BasicAnimation {
            from: Some(10.0),
            by: Some(5.0),
            duration: 1.0,
            ..BasicAnimation::default()
        };
        assert_close(by.sample(0.0, 0.0).value().unwrap(), 10.0);
        assert_close(by.sample(0.5, 0.0).value().unwrap(), 12.5);
        // byValue without fromValue starts at the current value.
        let by_only = BasicAnimation {
            by: Some(-4.0),
            duration: 1.0,
            ..BasicAnimation::default()
        };
        assert_close(by_only.sample(0.0, 20.0).value().unwrap(), 20.0);
        assert_close(by_only.sample(0.5, 20.0).value().unwrap(), 18.0);
        // Documented: toValue with byValue starts at (toValue - byValue).
        let to_and_by = BasicAnimation {
            to: Some(10.0),
            by: Some(-4.0),
            duration: 1.0,
            ..BasicAnimation::default()
        };
        assert_close(to_and_by.sample(0.0, 99.0).value().unwrap(), 14.0);
        assert_close(to_and_by.sample(0.5, 99.0).value().unwrap(), 12.0);
        // Three values are not documented, so fromValue/toValue win.
        let all_three = BasicAnimation {
            from: Some(0.0),
            to: Some(4.0),
            by: Some(100.0),
            duration: 1.0,
            ..BasicAnimation::default()
        };
        assert_close(all_three.sample(0.5, 0.0).value().unwrap(), 2.0);
    }

    #[test]
    fn single_endpoint_interpolates_to_the_current_value() {
        // Documented: toValue alone runs from the property's current value to
        // toValue; fromValue alone runs from fromValue to the current value.
        let to_only = BasicAnimation {
            to: Some(10.0),
            duration: 1.0,
            ..BasicAnimation::default()
        };
        assert_close(to_only.sample(0.0, 6.0).value().unwrap(), 6.0);
        assert_close(to_only.sample(0.5, 6.0).value().unwrap(), 8.0);
        let from_only = BasicAnimation {
            from: Some(1.0),
            duration: 1.0,
            ..BasicAnimation::default()
        };
        assert_close(from_only.sample(0.0, 9.0).value().unwrap(), 1.0);
        assert_close(from_only.sample(0.5, 9.0).value().unwrap(), 5.0);
        assert_close(from_only.sample(0.999, 9.0).value().unwrap(), 9.0 - 8.0 * 0.001);
        // All three nil interpolates the property's previous presentation value
        // to its current one, which needs history this runtime does not keep.
        let none = BasicAnimation {
            duration: 1.0,
            ..BasicAnimation::default()
        };
        assert_eq!(none.sample(0.5, 9.0), Sample::Undefined);
        assert_eq!(none.sample(0.5, 9.0).value(), None);
        assert!(!none.sample(0.5, 9.0).is_during());
    }

    #[test]
    fn timing_curves_match_documented_control_points() {
        // Published control points, endpoints implied at (0,0) and (1,1).
        assert_eq!(Timing::Linear.control_points(), None);
        assert_eq!(Timing::EaseIn.control_points(), Some((0.42, 0.0, 1.0, 1.0)));
        assert_eq!(Timing::EaseOut.control_points(), Some((0.0, 0.0, 0.58, 1.0)));
        assert_eq!(Timing::EaseInEaseOut.control_points(), Some((0.42, 0.0, 0.58, 1.0)));
        assert_eq!(
            Timing::Custom(0.25, 0.1, 0.25, 1.0).control_points(),
            Some((0.25, 0.1, 0.25, 1.0))
        );

        for curve in [
            Timing::Linear,
            Timing::EaseIn,
            Timing::EaseOut,
            Timing::EaseInEaseOut,
            Timing::Custom(0.25, 0.1, 0.25, 1.0),
        ] {
            assert_close(curve.progress(0.0), 0.0);
            assert_close(curve.progress(1.0), 1.0);
            // Monotonic and inside the unit square across the domain.
            let mut previous = 0.0;
            let mut x = 0.0;
            while x <= 1.0 {
                let y = curve.progress(x);
                assert!((0.0..=1.0).contains(&y), "{curve:?} left [0,1] at {x}");
                assert!(y >= previous - 1e-9, "{curve:?} not monotonic at {x}");
                previous = y;
                x += 0.01;
            }
        }

        // Linear pacing is the identity: progress equals elapsed fraction.
        assert_close(Timing::Linear.progress(0.25), 0.25);
        // easeIn starts slowly, easeOut starts quickly.
        assert!(Timing::EaseIn.progress(0.25) < 0.25);
        assert!(Timing::EaseOut.progress(0.25) > 0.25);
        // easeInEaseOut is symmetric about the midpoint.
        assert_close(Timing::EaseInEaseOut.progress(0.5), 0.5);
        for x in [0.1, 0.25, 0.4] {
            assert_close(
                Timing::EaseInEaseOut.progress(x) + Timing::EaseInEaseOut.progress(1.0 - x),
                1.0,
            );
        }
    }

    #[test]
    fn begin_time_speed_and_time_offset_map_local_time() {
        // local = (t - beginTime) * speed + timeOffset
        let a = BasicAnimation {
            from: Some(0.0),
            to: Some(10.0),
            duration: 1.0,
            begin_time: 1.0,
            ..BasicAnimation::default()
        };
        assert_close(a.local_time(1.5), 0.5);
        assert_close(a.sample(1.5, 0.0).value().unwrap(), 5.0);
        assert_eq!(a.sample(0.5, 0.0), Sample::Inactive);

        let fast = BasicAnimation { speed: 2.0, ..a.clone() };
        assert_close(fast.local_time(1.25), 0.5);
        assert_close(fast.sample(1.25, 0.0).value().unwrap(), 5.0);

        let offset = BasicAnimation { time_offset: 0.25, ..a.clone() };
        assert_close(offset.local_time(1.0), 0.25);
        assert_close(offset.sample(1.0, 0.0).value().unwrap(), 2.5);
    }

    #[test]
    fn repeat_count_runs_multiple_iterations() {
        let a = BasicAnimation {
            from: Some(0.0),
            to: Some(10.0),
            duration: 1.0,
            repeat_count: 2.0,
            ..BasicAnimation::default()
        };
        assert_close(a.active_duration(), 2.0);
        assert_close(a.sample(0.5, 0.0).value().unwrap(), 5.0);
        // Second iteration restarts from the fromValue.
        assert_close(a.sample(1.0, 0.0).value().unwrap(), 0.0);
        assert_close(a.sample(1.5, 0.0).value().unwrap(), 5.0);
        assert_eq!(a.sample(2.0, 0.0), Sample::Inactive);

        // A very large repeatCount is the documented "repeat forever" idiom.
        let forever = BasicAnimation {
            repeat_count: INFINITE_REPEAT,
            ..a.clone()
        };
        assert!(forever.is_active(1.0e6));
        assert!(forever.sample(1.0e6, 0.0).is_during());

        // repeatDuration bounds the active interval instead.
        let timed = BasicAnimation {
            repeat_duration: 0.5,
            ..a.clone()
        };
        assert_close(timed.active_duration(), 0.5);
        assert_eq!(timed.sample(0.6, 0.0), Sample::Inactive);
    }

    #[test]
    fn autoreverses_runs_alternate_iterations_backwards() {
        let a = BasicAnimation {
            from: Some(0.0),
            to: Some(10.0),
            duration: 1.0,
            repeat_count: 2.0,
            autoreverses: true,
            ..BasicAnimation::default()
        };
        assert_close(a.sample(0.5, 0.0).value().unwrap(), 5.0);
        // Second iteration runs back down: 25% into it means 75% of the range.
        assert_close(a.sample(1.25, 0.0).value().unwrap(), 7.5);
        assert_close(a.sample(1.75, 0.0).value().unwrap(), 2.5);
    }

    #[test]
    fn fill_mode_decides_the_values_outside_the_active_interval() {
        let base = BasicAnimation {
            from: Some(1.0),
            to: Some(3.0),
            duration: 1.0,
            ..BasicAnimation::default()
        };
        let removed = base.clone();
        assert_eq!(removed.sample(-0.5, 0.0), Sample::Inactive);
        assert_eq!(removed.sample(1.5, 0.0), Sample::Inactive);

        let backwards = BasicAnimation { fill_mode: FillMode::Backwards, ..base.clone() };
        assert_eq!(backwards.sample(-0.5, 0.0), Sample::Before(1.0));
        assert_eq!(backwards.sample(1.5, 0.0), Sample::Inactive);

        let forwards = BasicAnimation { fill_mode: FillMode::Forwards, ..base.clone() };
        assert_eq!(forwards.sample(-0.5, 0.0), Sample::Inactive);
        assert_eq!(forwards.sample(1.5, 0.0), Sample::After(3.0));

        let both = BasicAnimation { fill_mode: FillMode::Both, ..base.clone() };
        assert_eq!(both.sample(-0.5, 0.0), Sample::Before(1.0));
        assert_eq!(both.sample(1.5, 0.0), Sample::After(3.0));
        assert_close(both.sample(0.5, 0.0).value().unwrap(), 2.0);
    }

    #[test]
    fn zero_duration_contributes_nothing() {
        // CAAnimation's default duration is 0, which is an empty active
        // interval: the property's own value stands.
        let a = BasicAnimation {
            from: Some(0.0),
            to: Some(5.0),
            ..BasicAnimation::default()
        };
        assert_close(a.active_duration(), 0.0);
        assert_eq!(a.sample(0.0, 0.0), Sample::Inactive);
        assert!(!a.is_active(0.0));
    }

    #[test]
    fn setters_apply_and_report_unknown_selectors() {
        let mut a = BasicAnimation::default();
        assert!(a.apply("initWithKeyPath:", Value::Text("position.y")));
        assert_eq!(a.key_path.as_deref(), Some("position.y"));
        assert!(a.apply("setFromValue:", Value::Number(310.0)));
        assert!(a.apply("setToValue:", Value::Number(10.0)));
        assert!(a.apply("setDuration:", Value::Number(0.3)));
        assert!(a.apply("setAutoreverses:", Value::Flag(true)));
        assert!(a.apply("setFillMode:", Value::Text("forwards")));
        assert!(a.apply("setRepeatCount:", Value::Number(2.0)));
        assert!(a.apply("setRemovedOnCompletion:", Value::Flag(false)));
        assert!(a.apply("setAdditive:", Value::Flag(true)));
        assert_eq!(a.duration, 0.3);
        assert!(a.autoreverses);
        assert_eq!(a.fill_mode, FillMode::Forwards);
        assert_close(a.repeat_count, 2.0);
        assert!(!a.removed_on_completion);
        assert!(a.additive);
        // Negative duration and repeat counts clamp at zero rather than
        // producing a negative active interval.
        assert!(a.apply("setDuration:", Value::Number(-1.0)));
        assert_close(a.duration, 0.0);
        // Selectors outside the documented surface are reported, not dropped.
        assert!(!a.apply("setDelegate:", Value::Number(0.0)));
        assert!(!a.apply("keyPath", Value::Number(0.0)));

        assert!(a.set_timing_name("easeIn"));
        assert_eq!(a.timing, Timing::EaseIn);
        assert!(a.set_timing_name("easeOut"));
        assert_eq!(a.timing, Timing::EaseOut);
        assert!(a.set_timing_name("default"));
        assert_eq!(a.timing, Timing::EaseInEaseOut);
        assert!(!a.set_timing_name("kCAMediaTimingFunctionEaseInEaseOut"));
    }

    #[test]
    fn timing_function_changes_the_sampled_value() {
        // Same endpoints and time, different pacing: easeIn is behind linear at
        // the quarter point and easeOut is ahead of it.
        let mut anim = BasicAnimation {
            from: Some(0.0),
            to: Some(100.0),
            duration: 1.0,
            ..BasicAnimation::default()
        };
        let linear = anim.sample(0.25, 0.0).value().unwrap();
        anim.timing = Timing::EaseIn;
        let ease_in = anim.sample(0.25, 0.0).value().unwrap();
        anim.timing = Timing::EaseOut;
        let ease_out = anim.sample(0.25, 0.0).value().unwrap();
        assert_close(linear, 25.0);
        assert!(ease_in < linear, "easeIn {ease_in} not below linear {linear}");
        assert!(ease_out > linear, "easeOut {ease_out} not above linear {linear}");
        anim.timing = Timing::EaseInEaseOut;
        assert_close(anim.sample(0.5, 0.0).value().unwrap(), 50.0);
    }
}
