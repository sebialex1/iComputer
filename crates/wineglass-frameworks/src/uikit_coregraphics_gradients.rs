//! Core Graphics gradients: colour stops, the two documented gradient
//! geometries, and the per-pixel result a context would paint.
//!
//! Documented behaviour implemented here:
//!
//! * A `CGGradient` is an ordered list of colour stops. With
//!   `locations == NULL` the stops are evenly spaced across 0...1; otherwise
//!   the locations must be monotonically increasing, and a gradient whose
//!   locations are not is refused rather than silently reordered.
//! * Colours outside the stop range extend with the colour of the nearest
//!   stop. `kCGGradientDrawsBeforeStartLocation` (1) and
//!   `kCGGradientDrawsAfterEndLocation` (2) decide whether that extension is
//!   painted at all: without the flag the region is left untouched.
//! * `CGContextDrawLinearGradient` parameterises the gradient along the axis
//!   from `startPoint` to `endPoint`: the projection of a user-space point
//!   onto that axis, divided by the axis length squared, gives the stop
//!   parameter. Coincident start and end points leave the gradient
//!   undefined, so nothing is painted.
//! * `CGContextDrawRadialGradient` with concentric circles maps radius to the
//!   stop parameter, so the colour at `startRadius` is the first stop's and
//!   the colour at `endRadius` is the last stop's. Equal radii leave the
//!   gradient undefined and paint nothing.
//! * Interpolation happens between adjacent stops in the gradient's colour
//!   space, linearly per component, which is what a device-RGB gradient
//!   shows.
//!
//! Non-concentric radial gradients (a conic gradient between two circles)
//! are not implemented: the entry point records a ranked missing-API line and
//! paints nothing instead of drawing a wrong picture.
#![allow(dead_code)]

/// `kCGGradientDrawsBeforeStartLocation`.
pub const DRAWS_BEFORE_START: u32 = 1;
/// `kCGGradientDrawsAfterEndLocation`.
pub const DRAWS_AFTER_END: u32 = 2;

/// Upper bound on stops in one gradient, so a runaway guest cannot grow host
/// memory without limit.
pub const MAX_STOPS: usize = 256;

/// A colour with straight (non-premultiplied) components in 0...1.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Color {
    pub r: f64,
    pub g: f64,
    pub b: f64,
    pub a: f64,
}

impl Color {
    pub const fn rgba(r: f64, g: f64, b: f64, a: f64) -> Self {
        Self { r, g, b, a }
    }

    fn lerp(self, other: Color, t: f64) -> Color {
        Color {
            r: self.r + (other.r - self.r) * t,
            g: self.g + (other.g - self.g) * t,
            b: self.b + (other.b - self.b) * t,
            a: self.a + (other.a - self.a) * t,
        }
    }

    fn is_valid(&self) -> bool {
        [self.r, self.g, self.b, self.a]
            .iter()
            .all(|c| c.is_finite() && (0.0..=1.0).contains(c))
    }
}

/// One colour stop.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stop {
    pub color: Color,
    pub location: f64,
}

/// A `CGGradient` value.
#[derive(Clone, Debug, PartialEq)]
pub struct Gradient {
    stops: Vec<Stop>,
}

impl Gradient {
    /// `CGGradientCreateWithColorComponents`. `locations` of `None` means
    /// evenly spaced stops. Returns `None` for an unusable description:
    /// no colours, too many colours, a non-finite or out-of-range colour, or
    /// locations that are not monotonically increasing.
    pub fn new(colors: &[Color], locations: Option<&[f64]>) -> Option<Self> {
        if colors.is_empty() || colors.len() > MAX_STOPS {
            return None;
        }
        if !colors.iter().all(Color::is_valid) {
            return None;
        }
        let stops = match locations {
            None => {
                let last = colors.len().saturating_sub(1).max(1) as f64;
                colors
                    .iter()
                    .enumerate()
                    .map(|(i, color)| Stop {
                        color: *color,
                        location: if colors.len() == 1 {
                            0.0
                        } else {
                            i as f64 / last
                        },
                    })
                    .collect()
            }
            Some(locations) => {
                if locations.len() != colors.len() {
                    return None;
                }
                let mut previous = f64::NEG_INFINITY;
                for location in locations {
                    if !location.is_finite() || *location < previous {
                        return None;
                    }
                    previous = *location;
                }
                colors
                    .iter()
                    .zip(locations)
                    .map(|(color, location)| Stop {
                        color: *color,
                        location: *location,
                    })
                    .collect()
            }
        };
        Some(Self { stops })
    }

    pub fn stops(&self) -> &[Stop] {
        &self.stops
    }

    /// The colour at stop parameter `t`, extending with the nearest stop's
    /// colour outside the stop range. A single-stop gradient is that colour
    /// everywhere.
    pub fn color_at(&self, t: f64) -> Color {
        let first = self.stops[0];
        let last = self.stops[self.stops.len() - 1];
        if !t.is_finite() || t <= first.location {
            return first.color;
        }
        if t >= last.location {
            return last.color;
        }
        for pair in self.stops.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            if t >= a.location && t <= b.location {
                let span = b.location - a.location;
                if span <= 0.0 {
                    // Coincident stops: the later stop wins, as a hard edge.
                    return b.color;
                }
                return a.color.lerp(b.color, (t - a.location) / span);
            }
        }
        last.color
    }
}

/// What a context paints for one sample.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Paint {
    Color(Color),
    /// The sample falls where the gradient does not draw.
    Nothing,
}

/// Linear gradient geometry: the axis from `start` to `end`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Linear {
    pub start: (f64, f64),
    pub end: (f64, f64),
    pub options: u32,
}

impl Linear {
    /// The stop parameter at a user-space point.
    ///
    /// `None` when the axis is degenerate (coincident points) or the geometry
    /// is not finite: Core Graphics leaves such a gradient undefined, so
    /// nothing is painted.
    pub fn parameter(&self, point: (f64, f64)) -> Option<f64> {
        let (x0, y0) = self.start;
        let (x1, y1) = self.end;
        if ![x0, y0, x1, y1, point.0, point.1]
            .iter()
            .all(|v| v.is_finite())
        {
            return None;
        }
        let dx = x1 - x0;
        let dy = y1 - y0;
        let len_sq = dx * dx + dy * dy;
        if len_sq <= 0.0 {
            return None;
        }
        Some(((point.0 - x0) * dx + (point.1 - y0) * dy) / len_sq)
    }

    pub fn paint(&self, gradient: &Gradient, point: (f64, f64)) -> Paint {
        let Some(t) = self.parameter(point) else {
            return Paint::Nothing;
        };
        if t < 0.0 && self.options & DRAWS_BEFORE_START == 0 {
            return Paint::Nothing;
        }
        if t > 1.0 && self.options & DRAWS_AFTER_END == 0 {
            return Paint::Nothing;
        }
        Paint::Color(gradient.color_at(t))
    }
}

/// Radial gradient geometry between two concentric circles.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Radial {
    pub center: (f64, f64),
    pub start_radius: f64,
    pub end_radius: f64,
    pub options: u32,
}

impl Radial {
    /// The stop parameter at a user-space point.
    ///
    /// `None` when the radii are equal (undefined) or the geometry is not
    /// finite.
    pub fn parameter(&self, point: (f64, f64)) -> Option<f64> {
        let (cx, cy) = self.center;
        if ![cx, cy, self.start_radius, self.end_radius, point.0, point.1]
            .iter()
            .all(|v| v.is_finite())
        {
            return None;
        }
        let span = self.end_radius - self.start_radius;
        if span <= 0.0 {
            return None;
        }
        let dx = point.0 - cx;
        let dy = point.1 - cy;
        let distance = (dx * dx + dy * dy).sqrt();
        Some((distance - self.start_radius) / span)
    }

    pub fn paint(&self, gradient: &Gradient, point: (f64, f64)) -> Paint {
        let Some(t) = self.parameter(point) else {
            return Paint::Nothing;
        };
        if t < 0.0 && self.options & DRAWS_BEFORE_START == 0 {
            return Paint::Nothing;
        }
        if t > 1.0 && self.options & DRAWS_AFTER_END == 0 {
            return Paint::Nothing;
        }
        Paint::Color(gradient.color_at(t))
    }
}

/// Ranked accounting for gradient entry points this module cannot honour.
#[derive(Debug, Default)]
pub struct MissingGradient {
    counts: std::collections::BTreeMap<String, u64>,
}

impl MissingGradient {
    /// Record one hit. Returns a ranked line on the first hit and every 64th
    /// hit after that, so a hot unsupported path stays visible without
    /// flooding the log.
    pub fn note(&mut self, symbol: &str) -> Option<String> {
        let calls = {
            let entry = self.counts.entry(symbol.to_string()).or_insert(0);
            *entry = entry.saturating_add(1);
            *entry
        };
        if calls != 1 && calls % 64 != 0 {
            return None;
        }
        let total: u64 = self.counts.values().copied().sum();
        let mut ranked: Vec<(&String, &u64)> = self.counts.iter().collect();
        ranked.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        let rank = ranked
            .iter()
            .position(|(name, _)| name.as_str() == symbol)
            .map_or(0, |i| i + 1);
        Some(format!(
            "[CGGradient:missing] rank={rank}/{} {symbol} calls={calls} impact={calls} total_unsupported_calls={total} default=nothing-painted",
            ranked.len()
        ))
    }

    pub fn calls(&self, symbol: &str) -> u64 {
        self.counts.get(symbol).copied().unwrap_or(0)
    }
}

/// Handle table for `CGGradientRef` lifetimes, plus the ranked missing-API
/// accounting for the gradient entry points this module does not cover.
///
/// Handles are opaque and only meaningful to this table; they are never
/// dereferenced. `create` returns `None` for input that Core Graphics would
/// reject, which the caller must translate into a null `CGGradientRef`.
#[derive(Debug, Default)]
pub struct GradientTable {
    gradients: std::collections::HashMap<u64, Gradient>,
    next: u64,
    missing: MissingGradient,
}

impl GradientTable {
    /// Store a gradient and return its handle, or `None` when the inputs are
    /// invalid (matching the documented failable initialisers).
    pub fn create(&mut self, colors: &[Color], locations: Option<&[f64]>) -> Option<u64> {
        let gradient = Gradient::new(colors, locations)?;
        // Start at 1 so a handle is never mistaken for null.
        self.next = self.next.wrapping_add(1).max(1);
        let handle = self.next;
        self.gradients.insert(handle, gradient);
        Some(handle)
    }

    pub fn get(&self, handle: u64) -> Option<&Gradient> {
        self.gradients.get(&handle)
    }

    /// `CGGradientRelease`: dropping an unknown handle is a no-op, never a panic.
    pub fn release(&mut self, handle: u64) {
        self.gradients.remove(&handle);
    }

    pub fn count(&self) -> usize {
        self.gradients.len()
    }

    pub fn note_missing(&mut self, symbol: &str) -> Option<String> {
        self.missing.note(symbol)
    }

    pub fn missing(&self) -> &MissingGradient {
        &self.missing
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn black() -> Color {
        Color::rgba(0.0, 0.0, 0.0, 1.0)
    }

    fn white() -> Color {
        Color::rgba(1.0, 1.0, 1.0, 1.0)
    }

    fn two_stop() -> Gradient {
        Gradient::new(&[black(), white()], None).unwrap()
    }

    #[test]
    fn null_locations_are_evenly_spaced() {
        let gradient =
            Gradient::new(&[black(), Color::rgba(1.0, 0.0, 0.0, 1.0), white()], None).unwrap();
        let locations: Vec<f64> = gradient.stops().iter().map(|s| s.location).collect();
        assert_eq!(locations, vec![0.0, 0.5, 1.0]);
    }

    #[test]
    fn explicit_locations_must_be_monotonic() {
        assert!(Gradient::new(&[black(), white()], Some(&[0.0, 1.0])).is_some());
        assert!(Gradient::new(&[black(), white()], Some(&[0.0, 0.0])).is_some());
        assert!(Gradient::new(&[black(), white()], Some(&[0.5, 0.0])).is_none());
        assert!(Gradient::new(&[black(), white()], Some(&[f64::NAN, 1.0])).is_none());
        assert!(Gradient::new(&[black(), white()], Some(&[0.0])).is_none());
    }

    #[test]
    fn unusable_colour_lists_are_refused() {
        assert!(Gradient::new(&[], None).is_none());
        assert!(Gradient::new(&[Color::rgba(2.0, 0.0, 0.0, 1.0)], None).is_none());
        assert!(Gradient::new(&[Color::rgba(0.0, 0.0, 0.0, -0.1)], None).is_none());
        let too_many = vec![black(); MAX_STOPS + 1];
        assert!(Gradient::new(&too_many, None).is_none());
    }

    #[test]
    fn colour_is_interpolated_between_stops_and_clamped_outside() {
        let gradient = two_stop();
        assert_eq!(gradient.color_at(0.0), black());
        assert_eq!(gradient.color_at(0.5), Color::rgba(0.5, 0.5, 0.5, 1.0));
        assert_eq!(gradient.color_at(1.0), white());
        // Extension uses the nearest stop's colour.
        assert_eq!(gradient.color_at(-3.0), black());
        assert_eq!(gradient.color_at(9.0), white());
    }

    #[test]
    fn alpha_interpolates_with_the_colour() {
        let gradient = Gradient::new(
            &[
                Color::rgba(1.0, 0.0, 0.0, 0.0),
                Color::rgba(1.0, 0.0, 0.0, 1.0),
            ],
            None,
        )
        .unwrap();
        assert_eq!(gradient.color_at(0.25), Color::rgba(1.0, 0.0, 0.0, 0.25));
    }

    #[test]
    fn coincident_stops_make_a_hard_edge() {
        let gradient = Gradient::new(&[black(), white()], Some(&[0.5, 0.5])).unwrap();
        assert_eq!(gradient.color_at(0.4999), black());
        // The boundary belongs to the earlier stop; the jump is just above it.
        assert_eq!(gradient.color_at(0.5), black());
        assert_eq!(gradient.color_at(0.5001), white());
    }

    #[test]
    fn linear_parameter_projects_onto_the_axis() {
        let linear = Linear {
            start: (10.0, 10.0),
            end: (20.0, 10.0),
            options: 0,
        };
        assert_eq!(linear.parameter((15.0, 10.0)), Some(0.5));
        assert_eq!(linear.parameter((10.0, 99.0)), Some(0.0));
        assert_eq!(linear.parameter((25.0, 10.0)), Some(1.5));
    }

    #[test]
    fn linear_gradient_on_a_diagonal_axis() {
        let linear = Linear {
            start: (0.0, 0.0),
            end: (10.0, 10.0),
            options: 0,
        };
        // (5,5) sits halfway along the diagonal.
        assert_eq!(
            linear.paint(&two_stop(), (5.0, 5.0)),
            Paint::Color(Color::rgba(0.5, 0.5, 0.5, 1.0))
        );
    }

    #[test]
    fn coincident_linear_points_paint_nothing() {
        let linear = Linear {
            start: (4.0, 4.0),
            end: (4.0, 4.0),
            options: DRAWS_BEFORE_START | DRAWS_AFTER_END,
        };
        assert_eq!(linear.parameter((4.0, 4.0)), None);
        assert_eq!(linear.paint(&two_stop(), (4.0, 4.0)), Paint::Nothing);
    }

    #[test]
    fn extension_flags_decide_whether_outside_regions_paint() {
        let bare = Linear {
            start: (0.0, 0.0),
            end: (10.0, 0.0),
            options: 0,
        };
        let both = Linear {
            start: (0.0, 0.0),
            end: (10.0, 0.0),
            options: DRAWS_BEFORE_START | DRAWS_AFTER_END,
        };
        assert_eq!(bare.paint(&two_stop(), (-5.0, 0.0)), Paint::Nothing);
        assert_eq!(bare.paint(&two_stop(), (15.0, 0.0)), Paint::Nothing);
        assert_eq!(both.paint(&two_stop(), (-5.0, 0.0)), Paint::Color(black()));
        assert_eq!(both.paint(&two_stop(), (15.0, 0.0)), Paint::Color(white()));
    }

    #[test]
    fn only_the_requested_extension_side_paints() {
        let after = Linear {
            start: (0.0, 0.0),
            end: (10.0, 0.0),
            options: DRAWS_AFTER_END,
        };
        assert_eq!(after.paint(&two_stop(), (-5.0, 0.0)), Paint::Nothing);
        assert_eq!(after.paint(&two_stop(), (15.0, 0.0)), Paint::Color(white()));
    }

    #[test]
    fn radial_parameter_maps_radius_to_stop_position() {
        let radial = Radial {
            center: (0.0, 0.0),
            start_radius: 10.0,
            end_radius: 20.0,
            options: 0,
        };
        assert_eq!(radial.parameter((10.0, 0.0)), Some(0.0));
        assert_eq!(radial.parameter((15.0, 0.0)), Some(0.5));
        assert_eq!(radial.parameter((0.0, 20.0)), Some(1.0));
        assert_eq!(
            radial.paint(&two_stop(), (15.0, 0.0)),
            Paint::Color(Color::rgba(0.5, 0.5, 0.5, 1.0))
        );
    }

    #[test]
    fn radial_gradient_paints_inside_the_annulus_only() {
        let radial = Radial {
            center: (0.0, 0.0),
            start_radius: 5.0,
            end_radius: 10.0,
            options: 0,
        };
        assert_eq!(radial.paint(&two_stop(), (0.0, 0.0)), Paint::Nothing);
        assert_eq!(radial.paint(&two_stop(), (0.0, 30.0)), Paint::Nothing);
        assert_eq!(
            radial.paint(&two_stop(), (7.5, 0.0)),
            Paint::Color(Color::rgba(0.5, 0.5, 0.5, 1.0))
        );
    }

    #[test]
    fn equal_radii_paint_nothing() {
        let radial = Radial {
            center: (1.0, 1.0),
            start_radius: 4.0,
            end_radius: 4.0,
            options: DRAWS_BEFORE_START | DRAWS_AFTER_END,
        };
        assert_eq!(radial.parameter((5.0, 1.0)), None);
        assert_eq!(radial.paint(&two_stop(), (5.0, 1.0)), Paint::Nothing);
    }

    #[test]
    fn a_row_of_samples_shows_the_documented_ramp() {
        // A 100pt wide horizontal gradient evaluated every 25pt: black at the
        // start, mid grey in the middle, white at the end.
        let linear = Linear {
            start: (0.0, 0.0),
            end: (100.0, 0.0),
            options: 0,
        };
        let gradient = two_stop();
        let samples: Vec<Paint> = [0.0, 25.0, 50.0, 75.0, 100.0]
            .iter()
            .map(|x| linear.paint(&gradient, (*x, 0.0)))
            .collect();
        assert_eq!(samples[0], Paint::Color(black()));
        assert_eq!(samples[1], Paint::Color(Color::rgba(0.25, 0.25, 0.25, 1.0)));
        assert_eq!(samples[2], Paint::Color(Color::rgba(0.5, 0.5, 0.5, 1.0)));
        assert_eq!(samples[3], Paint::Color(Color::rgba(0.75, 0.75, 0.75, 1.0)));
        assert_eq!(samples[4], Paint::Color(white()));
    }

    #[test]
    fn missing_accounting_ranks_by_call_count() {
        let mut missing = MissingGradient::default();
        assert!(missing.note("CGContextDrawConicGradient").is_some());
        assert!(missing.note("CGContextDrawConicGradient").is_none());
        let line = missing.note("CGGradientCreateWithColors").unwrap();
        assert!(
            line.contains("rank=2/2 CGGradientCreateWithColors"),
            "{line}"
        );
        assert_eq!(missing.calls("CGContextDrawConicGradient"), 2);
    }

    #[test]
    fn missing_accounting_reports_every_64th_call() {
        let mut missing = MissingGradient::default();
        assert!(missing.note("CGContextDrawConicGradient").is_some());
        for _ in 0..62 {
            assert!(missing.note("CGContextDrawConicGradient").is_none());
        }
        // The 64th call reports again.
        let line = missing.note("CGContextDrawConicGradient").unwrap();
        assert!(line.contains("calls=64"), "{line}");
    }
    #[test]
    fn table_round_trips_handles_and_rejects_bad_input() {
        let mut table = GradientTable::default();
        let handle = table.create(&[black(), white()], None).unwrap();
        assert!(handle != 0);
        assert_eq!(table.count(), 1);
        assert_eq!(table.get(handle).unwrap().stops().len(), 2);
        // An empty colour list is not a gradient, so no handle is vended.
        assert!(table.create(&[], None).is_none());
        // Neither are locations that move backwards.
        assert!(table
            .create(&[black(), white()], Some(&[0.8, 0.2]))
            .is_none());
        assert_eq!(table.count(), 1);
        // Handles are distinct per live gradient.
        let second = table.create(&[white(), black()], None).unwrap();
        assert!(second != handle);
        assert_eq!(table.count(), 2);
        table.release(handle);
        assert!(table.get(handle).is_none());
        assert_eq!(table.count(), 1);
        // Releasing twice, or releasing a handle never vended, is harmless.
        table.release(handle);
        table.release(0);
        assert_eq!(table.count(), 1);
    }

    #[test]
    fn table_reports_missing_symbols_through_its_own_accounting() {
        let mut table = GradientTable::default();
        let line = table.note_missing("CGContextDrawConicGradient").unwrap();
        assert!(line.starts_with("[CGGradient:missing] rank=1/1"), "{line}");
        assert_eq!(table.missing().calls("CGContextDrawConicGradient"), 1);
    }
}
