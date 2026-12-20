//! GLES2 texture filter modes: legal values, documented defaults, and the
//! mipmap-completeness rule the engine has to decide about.
//!
//! The guest-visible state is two enums per texture object. The OpenGL ES 2.0
//! full specification gives their legal value sets and initial values
//! (<https://registry.khronos.org/OpenGL/specs/es/2.0/es_full_spec_2.0.pdf>,
//! table in section 3.7 "Texturing"):
//!
//! * `TEXTURE_MIN_FILTER`: `NEAREST`, `LINEAR`, `NEAREST_MIPMAP_NEAREST`,
//!   `NEAREST_MIPMAP_LINEAR`, `LINEAR_MIPMAP_NEAREST`, `LINEAR_MIPMAP_LINEAR`.
//! * `TEXTURE_MAG_FILTER`: `NEAREST`, `LINEAR` — "There are two possible values
//!   for TEXTURE_MAG_FILTER".
//! * "In the initial state, the value assigned to TEXTURE_MIN_FILTER is
//!   NEAREST_MIPMAP_LINEAR, and the value for TEXTURE_MAG_FILTER is LINEAR."
//! * The four `*_MIPMAP_*` minification values "each require the use of a
//!   mipmap".
//!
//! The enum values themselves come from the Khronos headers
//! (<https://registry.khronos.org/OpenGL/api/GLES/gl.h>): `NEAREST` 0x2600,
//! `LINEAR` 0x2601, `NEAREST_MIPMAP_NEAREST` 0x2700, `LINEAR_MIPMAP_NEAREST`
//! 0x2701, `NEAREST_MIPMAP_LINEAR` 0x2702, `LINEAR_MIPMAP_LINEAR` 0x2703,
//! `TEXTURE_MAG_FILTER` 0x2800, `TEXTURE_MIN_FILTER` 0x2801.
//!
//! What this module decides, and why it has to:
//!
//! * A write of an illegal enum is `GL_INVALID_ENUM` and must leave the stored
//!   filter untouched. Before this module the parameter store accepted any
//!   pair, so an illegal magnification filter (a mipmap enum, say) was recorded
//!   as if legal and then silently dropped at sample time.
//! * Guest textures here carry level zero only. A mipmap minification filter
//!   therefore refers to a mip chain that does not exist. The specification
//!   makes such a texture incomplete, and sampling an incomplete texture
//!   returns `(0, 0, 0, 1)`. That is modeled exactly by [`sampling`], and the
//!   engine's deliberate deviation — filter level zero with the within-level
//!   component of the requested filter — is modeled by [`degraded_sampling`]
//!   and reported at runtime, because rendering every mipmap-filtered texture
//!   as opaque black would be a far larger lie than filtering level zero.

// ---- standalone-core-begin ----
// Everything between the markers depends on nothing from the crate, so a
// harness can compile this region alone and run the unit tests below.

/// `GL_NEAREST`.
pub const NEAREST: u32 = 0x2600;
/// `GL_LINEAR`.
pub const LINEAR: u32 = 0x2601;
/// `GL_NEAREST_MIPMAP_NEAREST`.
pub const NEAREST_MIPMAP_NEAREST: u32 = 0x2700;
/// `GL_LINEAR_MIPMAP_NEAREST`.
pub const LINEAR_MIPMAP_NEAREST: u32 = 0x2701;
/// `GL_NEAREST_MIPMAP_LINEAR` — the documented initial minification filter.
pub const NEAREST_MIPMAP_LINEAR: u32 = 0x2702;
/// `GL_LINEAR_MIPMAP_LINEAR`.
pub const LINEAR_MIPMAP_LINEAR: u32 = 0x2703;
/// `GL_TEXTURE_MAG_FILTER`.
pub const TEXTURE_MAG_FILTER: u32 = 0x2800;
/// `GL_TEXTURE_MIN_FILTER`.
pub const TEXTURE_MIN_FILTER: u32 = 0x2801;
/// `GL_INVALID_ENUM`, the error a caller must raise for an illegal filter enum.
pub const INVALID_ENUM: u32 = 0x0500;

/// The value an incomplete texture samples to, in RGBA.
pub const INCOMPLETE_SAMPLE: [f32; 4] = [0.0, 0.0, 0.0, 1.0];

/// A filter that interpolates within one level of detail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Base {
    Nearest,
    Linear,
}

impl Base {
    pub fn gl(self) -> u32 {
        match self {
            Base::Nearest => NEAREST,
            Base::Linear => LINEAR,
        }
    }

    pub fn from_gl(value: u32) -> Option<Self> {
        match value {
            NEAREST => Some(Base::Nearest),
            LINEAR => Some(Base::Linear),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Base::Nearest => "nearest",
            Base::Linear => "linear",
        }
    }
}

/// `TEXTURE_MAG_FILTER`: exactly two legal values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MagFilter {
    Nearest,
    Linear,
}

impl MagFilter {
    pub fn from_gl(value: u32) -> Option<Self> {
        match value {
            NEAREST => Some(MagFilter::Nearest),
            LINEAR => Some(MagFilter::Linear),
            // The mipmap enums are minification-only: "There are two possible
            // values for TEXTURE_MAG_FILTER".
            _ => None,
        }
    }

    pub fn gl(self) -> u32 {
        self.base().gl()
    }

    pub fn base(self) -> Base {
        match self {
            MagFilter::Nearest => Base::Nearest,
            MagFilter::Linear => Base::Linear,
        }
    }
}

/// `TEXTURE_MIN_FILTER`: six legal values, four of which require a mipmap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MinFilter {
    Nearest,
    Linear,
    NearestMipmapNearest,
    LinearMipmapNearest,
    NearestMipmapLinear,
    LinearMipmapLinear,
}

impl MinFilter {
    pub fn from_gl(value: u32) -> Option<Self> {
        match value {
            NEAREST => Some(MinFilter::Nearest),
            LINEAR => Some(MinFilter::Linear),
            NEAREST_MIPMAP_NEAREST => Some(MinFilter::NearestMipmapNearest),
            LINEAR_MIPMAP_NEAREST => Some(MinFilter::LinearMipmapNearest),
            NEAREST_MIPMAP_LINEAR => Some(MinFilter::NearestMipmapLinear),
            LINEAR_MIPMAP_LINEAR => Some(MinFilter::LinearMipmapLinear),
            _ => None,
        }
    }

    pub fn gl(self) -> u32 {
        match self {
            MinFilter::Nearest => NEAREST,
            MinFilter::Linear => LINEAR,
            MinFilter::NearestMipmapNearest => NEAREST_MIPMAP_NEAREST,
            MinFilter::LinearMipmapNearest => LINEAR_MIPMAP_NEAREST,
            MinFilter::NearestMipmapLinear => NEAREST_MIPMAP_LINEAR,
            MinFilter::LinearMipmapLinear => LINEAR_MIPMAP_LINEAR,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            MinFilter::Nearest => "nearest",
            MinFilter::Linear => "linear",
            MinFilter::NearestMipmapNearest => "nearest-mipmap-nearest",
            MinFilter::LinearMipmapNearest => "linear-mipmap-nearest",
            MinFilter::NearestMipmapLinear => "nearest-mipmap-linear",
            MinFilter::LinearMipmapLinear => "linear-mipmap-linear",
        }
    }

    /// The four `*_MIPMAP_*` values "each require the use of a mipmap".
    pub fn needs_mipmap(self) -> bool {
        !matches!(self, MinFilter::Nearest | MinFilter::Linear)
    }

    /// The within-level component: how each mipmap level is filtered.
    pub fn level_filter(self) -> Base {
        match self {
            MinFilter::Nearest | MinFilter::NearestMipmapNearest => Base::Nearest,
            MinFilter::NearestMipmapLinear => {
                // `NEAREST_MIPMAP_LINEAR` filters nearest within each of two
                // levels and blends between them.
                Base::Nearest
            }
            MinFilter::Linear | MinFilter::LinearMipmapNearest | MinFilter::LinearMipmapLinear => {
                Base::Linear
            }
        }
    }

    /// The between-level component, for the mipmap values.
    pub fn between_levels(self) -> Option<Base> {
        match self {
            MinFilter::Nearest | MinFilter::Linear => None,
            MinFilter::NearestMipmapNearest | MinFilter::LinearMipmapNearest => Some(Base::Nearest),
            MinFilter::NearestMipmapLinear | MinFilter::LinearMipmapLinear => Some(Base::Linear),
        }
    }
}

/// The pair stored per texture object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Filters {
    pub min: MinFilter,
    pub mag: MagFilter,
}

impl Filters {
    /// "In the initial state, the value assigned to TEXTURE_MIN_FILTER is
    /// NEAREST_MIPMAP_LINEAR, and the value for TEXTURE_MAG_FILTER is LINEAR."
    pub fn initial() -> Self {
        Filters {
            min: MinFilter::NearestMipmapLinear,
            mag: MagFilter::Linear,
        }
    }
}

impl Default for Filters {
    fn default() -> Self {
        Filters::initial()
    }
}

impl Filters {
    /// The raw enum this state stores for `pname`, so a caller can write it back
    /// into a parameter map.
    pub fn value_for(&self, pname: u32) -> u32 {
        match pname {
            TEXTURE_MIN_FILTER => self.min.gl(),
            TEXTURE_MAG_FILTER => self.mag.gl(),
            _ => 0,
        }
    }
}

/// Rebuild the filter state from a parameter map, treating an absent or illegal
/// stored value as the documented initial value. With [`write`] guarding every
/// store, an illegal value can only come from state written before this module
/// existed.
pub fn filters_from_params(min: Option<u32>, mag: Option<u32>) -> Filters {
    let initial = Filters::initial();
    Filters {
        min: min.and_then(MinFilter::from_gl).unwrap_or(initial.min),
        mag: mag.and_then(MagFilter::from_gl).unwrap_or(initial.mag),
    }
}

/// The outcome of one `glTexParameteri` write on a filter parameter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Write {
    /// The value is legal; this is the new state.
    Accepted(Filters),
    /// The value is not a legal enum for this parameter: `GL_INVALID_ENUM`, and
    /// the stored filter keeps its old value.
    InvalidEnum,
    /// Not a filter parameter; the caller keeps handling it.
    NotAFilter,
}

/// `glTexParameteri` for the two filter parameters.
pub fn write(current: Filters, pname: u32, value: u32) -> Write {
    match pname {
        TEXTURE_MIN_FILTER => match MinFilter::from_gl(value) {
            Some(min) => Write::Accepted(Filters { min, ..current }),
            None => Write::InvalidEnum,
        },
        TEXTURE_MAG_FILTER => match MagFilter::from_gl(value) {
            Some(mag) => Write::Accepted(Filters { mag, ..current }),
            None => Write::InvalidEnum,
        },
        _ => Write::NotAFilter,
    }
}

/// `glTexParameterf`/`glTexParameterfv` for the two filter parameters.
///
/// The filter enums are all small integers and every legal value is exactly
/// representable as an `f32`, so a legal write converts without any rounding
/// decision. A value that is not exactly a legal enum is refused as
/// `GL_INVALID_ENUM` rather than rounded into one: the specification defines a
/// conversion for float parameters but inventing a rounding rule here would be
/// a guess, and only a guest bug produces a fractional filter enum.
pub fn write_float(current: Filters, pname: u32, value: f32) -> Write {
    if !matches!(pname, TEXTURE_MIN_FILTER | TEXTURE_MAG_FILTER) {
        return Write::NotAFilter;
    }
    if !value.is_finite() || value < 0.0 || value > u32::MAX as f32 {
        return Write::InvalidEnum;
    }
    let rounded = value.trunc();
    if rounded != value {
        return Write::InvalidEnum;
    }
    write(current, pname, rounded as u32)
}

/// What a sampler can do with these filters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sampling {
    /// Filter level zero with the given within-level filters.
    Filtered { min: Base, mag: Base },
    /// An incomplete texture: the specification says it samples to
    /// [`INCOMPLETE_SAMPLE`].
    Incomplete,
}

/// The specification's answer: a mipmap minification filter with no mip chain
/// makes the texture incomplete.
pub fn sampling(filters: Filters, mipmaps_available: bool) -> Sampling {
    if filters.min.needs_mipmap() && !mipmaps_available {
        return Sampling::Incomplete;
    }
    Sampling::Filtered {
        min: filters.min.level_filter(),
        mag: filters.mag.base(),
    }
}

/// The engine's deliberate deviation from [`sampling`]: filter level zero with
/// the within-level component of whatever was requested, instead of sampling
/// opaque black. Every degradation is reported at runtime by the adapter.
pub fn degraded_sampling(filters: Filters) -> Sampling {
    Sampling::Filtered {
        min: filters.min.level_filter(),
        mag: filters.mag.base(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_state_is_the_documented_one() {
        let filters = Filters::initial();
        assert_eq!(filters.min.gl(), NEAREST_MIPMAP_LINEAR);
        assert_eq!(filters.mag.gl(), LINEAR);
        assert_eq!(Filters::default(), filters, "Default agrees with the spec");
    }

    #[test]
    fn magnification_accepts_exactly_two_enums() {
        let mut accepted = Vec::new();
        for value in 0u32..=0x3000 {
            if let Write::Accepted(filters) = write(Filters::initial(), TEXTURE_MAG_FILTER, value) {
                accepted.push((value, filters.mag));
            }
        }
        let values: Vec<u32> = accepted.iter().map(|(value, _)| *value).collect();
        assert_eq!(values, vec![NEAREST, LINEAR], "only NEAREST and LINEAR");
        assert_eq!(accepted[0].1, MagFilter::Nearest);
        assert_eq!(accepted[1].1, MagFilter::Linear);
    }

    #[test]
    fn minification_accepts_exactly_six_enums() {
        let mut values = Vec::new();
        for value in 0u32..=0x3000 {
            if let Write::Accepted(filters) = write(Filters::initial(), TEXTURE_MIN_FILTER, value) {
                values.push((value, filters.min));
            }
        }
        assert_eq!(
            values.iter().map(|(value, _)| *value).collect::<Vec<u32>>(),
            vec![
                NEAREST,
                LINEAR,
                NEAREST_MIPMAP_NEAREST,
                LINEAR_MIPMAP_NEAREST,
                NEAREST_MIPMAP_LINEAR,
                LINEAR_MIPMAP_LINEAR
            ]
        );
        for (value, min) in values {
            assert_eq!(min.gl(), value, "round trip");
        }
    }

    #[test]
    fn illegal_enums_leave_the_stored_filter_untouched() {
        let start = Filters::initial();
        for value in [0u32, 1, 0x2602, 0x2704, 0x812f, 0x2901, u32::MAX] {
            assert_eq!(
                write(start, TEXTURE_MAG_FILTER, value),
                Write::InvalidEnum,
                "mag {value:#x}"
            );
            assert_eq!(
                write(start, TEXTURE_MIN_FILTER, value),
                Write::InvalidEnum,
                "min {value:#x}"
            );
        }
        // A mipmap enum is legal for minification but never for magnification.
        assert_eq!(
            write(start, TEXTURE_MAG_FILTER, LINEAR_MIPMAP_LINEAR),
            Write::InvalidEnum
        );
        assert!(matches!(
            write(start, TEXTURE_MIN_FILTER, LINEAR_MIPMAP_LINEAR),
            Write::Accepted(_)
        ));
    }

    #[test]
    fn a_write_only_moves_its_own_axis() {
        let start = Filters::initial();
        let Write::Accepted(after_min) = write(start, TEXTURE_MIN_FILTER, NEAREST) else {
            panic!("legal min write");
        };
        assert_eq!(after_min.min, MinFilter::Nearest);
        assert_eq!(after_min.mag, start.mag, "magnification unchanged");
        let Write::Accepted(after_mag) = write(start, TEXTURE_MAG_FILTER, NEAREST) else {
            panic!("legal mag write");
        };
        assert_eq!(after_mag.mag, MagFilter::Nearest);
        assert_eq!(after_mag.min, start.min, "minification unchanged");
    }

    #[test]
    fn non_filter_parameters_are_left_to_the_caller() {
        for pname in [0x2802, 0x2803, 0x813c, 0x0de1, 0] {
            assert_eq!(write(Filters::initial(), pname, NEAREST), Write::NotAFilter);
            assert_eq!(
                write_float(Filters::initial(), pname, 1.0),
                Write::NotAFilter
            );
        }
    }

    #[test]
    fn mipmap_filters_are_exactly_the_four_that_need_a_mipmap() {
        for (value, needs) in [
            (NEAREST, false),
            (LINEAR, false),
            (NEAREST_MIPMAP_NEAREST, true),
            (LINEAR_MIPMAP_NEAREST, true),
            (NEAREST_MIPMAP_LINEAR, true),
            (LINEAR_MIPMAP_LINEAR, true),
        ] {
            let min = MinFilter::from_gl(value).expect("legal");
            assert_eq!(min.needs_mipmap(), needs, "{value:#x}");
        }
    }

    #[test]
    fn within_level_and_between_level_components_follow_the_names() {
        assert_eq!(MinFilter::Nearest.level_filter(), Base::Nearest);
        assert_eq!(MinFilter::Linear.level_filter(), Base::Linear);
        assert_eq!(
            MinFilter::NearestMipmapNearest.level_filter(),
            Base::Nearest
        );
        assert_eq!(
            MinFilter::NearestMipmapNearest.between_levels(),
            Some(Base::Nearest)
        );
        assert_eq!(MinFilter::LinearMipmapNearest.level_filter(), Base::Linear);
        assert_eq!(
            MinFilter::LinearMipmapNearest.between_levels(),
            Some(Base::Nearest)
        );
        assert_eq!(MinFilter::NearestMipmapLinear.level_filter(), Base::Nearest);
        assert_eq!(
            MinFilter::NearestMipmapLinear.between_levels(),
            Some(Base::Linear)
        );
        assert_eq!(MinFilter::LinearMipmapLinear.level_filter(), Base::Linear);
        assert_eq!(
            MinFilter::LinearMipmapLinear.between_levels(),
            Some(Base::Linear)
        );
        assert_eq!(MinFilter::Nearest.between_levels(), None);
        assert_eq!(MinFilter::Linear.between_levels(), None);
    }

    #[test]
    fn a_mipmap_minification_filter_without_mipmaps_is_incomplete() {
        // The documented initial state is itself such a filter.
        assert_eq!(
            sampling(Filters::initial(), false),
            Sampling::Incomplete,
            "level zero only, so the initial min filter is incomplete"
        );
        assert_eq!(INCOMPLETE_SAMPLE, [0.0, 0.0, 0.0, 1.0]);
        // With a mip chain it is a normal filtered sample.
        assert_eq!(
            sampling(Filters::initial(), true),
            Sampling::Filtered {
                min: Base::Nearest,
                mag: Base::Linear
            }
        );
        // NEAREST/LINEAR never need a chain.
        for min in [MinFilter::Nearest, MinFilter::Linear] {
            let filters = Filters {
                min,
                mag: MagFilter::Nearest,
            };
            assert_eq!(
                sampling(filters, false),
                Sampling::Filtered {
                    min: min.level_filter(),
                    mag: Base::Nearest
                }
            );
        }
    }

    #[test]
    fn the_engine_degradation_uses_the_within_level_component() {
        for (value, expected) in [
            (NEAREST_MIPMAP_NEAREST, Base::Nearest),
            (LINEAR_MIPMAP_NEAREST, Base::Linear),
            (NEAREST_MIPMAP_LINEAR, Base::Nearest),
            (LINEAR_MIPMAP_LINEAR, Base::Linear),
        ] {
            let filters = Filters {
                min: MinFilter::from_gl(value).expect("legal"),
                mag: MagFilter::Linear,
            };
            assert_eq!(
                degraded_sampling(filters),
                Sampling::Filtered {
                    min: expected,
                    mag: Base::Linear
                },
                "{value:#x}"
            );
        }
        // Non-mipmap filters degrade to themselves.
        for value in [NEAREST, LINEAR] {
            let filters = Filters {
                min: MinFilter::from_gl(value).expect("legal"),
                mag: MagFilter::Nearest,
            };
            assert_eq!(degraded_sampling(filters), sampling(filters, false));
        }
    }

    #[test]
    fn float_writes_accept_exact_legal_enums_and_refuse_the_rest() {
        let start = Filters::initial();
        assert_eq!(
            write_float(start, TEXTURE_MIN_FILTER, NEAREST as f32),
            write(start, TEXTURE_MIN_FILTER, NEAREST)
        );
        assert_eq!(
            write_float(start, TEXTURE_MAG_FILTER, LINEAR as f32),
            write(start, TEXTURE_MAG_FILTER, LINEAR)
        );
        for value in [
            NEAREST as f32 + 0.5,
            -1.0,
            f32::NAN,
            f32::INFINITY,
            0.0,
            1.0,
        ] {
            assert_eq!(
                write_float(start, TEXTURE_MAG_FILTER, value),
                Write::InvalidEnum,
                "{value}"
            );
        }
        // A legal mipmap enum stays legal for minification through the float path.
        assert!(matches!(
            write_float(start, TEXTURE_MIN_FILTER, LINEAR_MIPMAP_NEAREST as f32),
            Write::Accepted(_)
        ));
    }

    #[test]
    fn state_rebuilds_from_a_parameter_map_with_documented_defaults() {
        // Nothing stored: the documented initial state.
        assert_eq!(filters_from_params(None, None), Filters::initial());
        // Legal values are taken as stored.
        assert_eq!(
            filters_from_params(Some(LINEAR), Some(NEAREST)),
            Filters {
                min: MinFilter::Linear,
                mag: MagFilter::Nearest
            }
        );
        // An illegal stored value falls back to the initial value, not to a guess.
        assert_eq!(
            filters_from_params(Some(0x2602), Some(LINEAR_MIPMAP_LINEAR)),
            Filters {
                min: MinFilter::NearestMipmapLinear,
                mag: MagFilter::Linear
            }
        );
    }

    #[test]
    fn value_for_writes_back_the_enum_of_the_named_parameter() {
        let filters = Filters {
            min: MinFilter::LinearMipmapNearest,
            mag: MagFilter::Nearest,
        };
        assert_eq!(filters.value_for(TEXTURE_MIN_FILTER), LINEAR_MIPMAP_NEAREST);
        assert_eq!(filters.value_for(TEXTURE_MAG_FILTER), NEAREST);
        assert_eq!(filters.value_for(0x2802), 0, "not a filter parameter");
    }

    #[test]
    fn every_legal_enum_maps_to_one_of_the_two_engine_filters() {
        for value in [NEAREST, LINEAR] {
            assert!(Base::from_gl(value).is_some());
            assert!(MagFilter::from_gl(value).is_some());
            assert!(MinFilter::from_gl(value).is_some());
        }
        for value in [
            NEAREST_MIPMAP_NEAREST,
            LINEAR_MIPMAP_NEAREST,
            NEAREST_MIPMAP_LINEAR,
            LINEAR_MIPMAP_LINEAR,
        ] {
            let min = MinFilter::from_gl(value).expect("legal");
            assert!(matches!(min.level_filter(), Base::Nearest | Base::Linear));
            assert_eq!(min.gl(), value);
        }
        assert_eq!(Base::Nearest.name(), "nearest");
        assert_eq!(Base::Linear.name(), "linear");
        assert_eq!(MinFilter::LinearMipmapLinear.name(), "linear-mipmap-linear");
    }
}
// ---- standalone-core-end ----

use std::sync::{Mutex, OnceLock};

/// Ranked missing-API accounting for the deviations this module has to report.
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
    let mut out = format!("texture filter modes: {} distinct\n", ranked.len());
    for (i, ((api, reason), calls)) in ranked.iter().take(top).enumerate() {
        out.push_str(&format!("#{} calls={} {api} ({reason})\n", i + 1, calls));
    }
    out
}

/// Drops the reported-once bookkeeping, so a fresh guest run reports again.
pub(super) fn reset() {
    missing_slot()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clear();
}

/// The within-level filter for a stored minification or magnification enum, for
/// callers that resolve one parameter at a time (the draw path's sampler
/// construction). Answers `None` for anything that is not a filter enum, so the
/// caller keeps its own fallback for unset parameters. A mipmap minification
/// value resolves to its within-level component and reports the deviation once.
pub(super) fn base_filter(value: u32) -> Option<Base> {
    let base =
        Base::from_gl(value).or_else(|| MinFilter::from_gl(value).map(MinFilter::level_filter))?;
    if MinFilter::from_gl(value).is_some_and(MinFilter::needs_mipmap) {
        report_mipmap_deviation();
    }
    Some(base)
}

/// One-time report of the deliberate deviation from the incomplete-texture rule.
fn report_mipmap_deviation() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static REPORTED: AtomicBool = AtomicBool::new(false);
    if !REPORTED.load(Ordering::Relaxed) && !REPORTED.swap(true, Ordering::Relaxed) {
        note_missing(
            "GL_TEXTURE_MIN_FILTER mipmap mode",
            "guest textures carry level zero only; level zero is filtered \
             with the requested within-level component instead of sampling \
             the incomplete texture's (0,0,0,1)",
        );
    }
}

/// The sampler decision the draw path needs, reporting the one deviation from
/// the specification that the engine makes on purpose.
///
/// This sits on the per-draw path, so the "already reported" gate is a single
/// atomic test rather than a lock: only the first mipmap-filtered draw pays for
/// the ranked line.
pub(super) fn sampler_filters(filters: Filters) -> (Base, Base) {
    if filters.min.needs_mipmap() {
        report_mipmap_deviation();
    }
    match degraded_sampling(filters) {
        Sampling::Filtered { min, mag } => (min, mag),
        // Unreachable: degraded_sampling never answers Incomplete. Kept total
        // rather than unwrapped so a future policy change cannot panic in draw.
        Sampling::Incomplete => (Base::Nearest, Base::Nearest),
    }
}
