//! `NSByteCountFormatter`: byte counts rendered with the documented unit,
//! count and rounding switches.
//!
//! Apple documents the pieces but not a reference table of output strings, so
//! every rule below is tied to a documented statement:
//!
//! - count styles: `CountStyleDecimal` shows 1000 bytes as `1 KB`,
//!   `CountStyleBinary` shows 1024 bytes as `1 KB`; `CountStyleFile` and
//!   `CountStyleMemory` are platform-specific aliases, documented as decimal
//!   and binary respectively for macOS 10.8
//!   (<https://developer.apple.com/documentation/foundation/bytecountformatter/countstyle-swift.enum/decimal>,
//!   <https://developer.apple.com/documentation/foundation/bytecountformatter/countstyle-swift.enum/binary>,
//!   <https://developer.apple.com/documentation/foundation/bytecountformatter/countstyle-swift.enum/file>).
//!   iOS is documented only as "platform specific", so this model binds file to
//!   decimal and memory to binary - the only mapping Apple publishes - and says
//!   so rather than guessing a different iOS ratio.
//! - `countStyle` defaults to `CountStyleFile`; `includesCount`, `includesUnit`,
//!   `adaptive` and `allowsNonnumericFormatting` default to true;
//!   `includesActualByteCount` and `zeroPadsFractionDigits` default to false
//!   (<https://developer.apple.com/documentation/foundation/bytecountformatter/countstyle-swift.property>,
//!   <https://developer.apple.com/documentation/foundation/bytecountformatter/includescount>,
//!   <https://developer.apple.com/documentation/foundation/bytecountformatter/includesunit>,
//!   <https://developer.apple.com/documentation/foundation/bytecountformatter/isadaptive>,
//!   <https://developer.apple.com/documentation/foundation/bytecountformatter/includesactualbytecount>,
//!   <https://developer.apple.com/documentation/foundation/bytecountformatter/1409630-zeropadsfractiondigits>).
//! - the adaptive algorithm uses "0 fraction digits for bytes and KB; 1 fraction
//!   digits for MB; 2 for GB and above", and without it the formatter "always
//!   tries to show at least three significant digits" ([`isAdaptive`] doc above).
//! - `zeroPadsFractionDigits` keeps trailing fraction zeros: 1.19 and 1.2 GB
//!   render as `1.19 GB` and `1.20 GB` with it on, `1.2 GB` without it
//!   ([`zeroPadsFractionDigits`] doc above).
//! - `includesActualByteCount` renders the exact count parenthetically, e.g.
//!   `723 KB (722,842 bytes)`, and has no effect unless both the count and the
//!   unit are included ([`includesActualByteCount`] doc above).
//! - `includesCount` with `includesUnit` off drops the unit: "a value of 723 KB
//!   is formatted as `723`" ([`includesCount`] doc above).
//! - `allowedUnits` restricts the units used; `UseDefault` (0) means the
//!   platform default set ([`allowedUnits`] doc above). Raw option values come
//!   from the public header as translated by objc2: `UseBytes = 1 << 0` through
//!   `UseZB = 1 << 7`, `UseYBOrHigher = 0x0FF << 8`, `UseAll = 0x0FFFF`
//!   (<https://docs.rs/objc2-foundation/latest/src/objc2_foundation/generated/NSByteCountFormatter.rs.html>).
//!
//! Deliberate, clearly-labelled choices where Apple documents nothing:
//! - rounding is half away from zero and never leaves a count that rounds up to
//!   the next largest allowed unit showing as e.g. `1000 KB`; it promotes to
//!   `1 MB` instead. Apple does not document which side of that edge it picks.
//! - "1 byte" is singular; every other count uses "bytes".
//! - zero renders as `0 bytes` (the documented nonnumeric handling is
//!   locale-specific and this layer has no locale tables).
//! - `includesCount` off with `includesUnit` on renders the unit alone, the
//!   complement of the documented count-only case.
//! - separators are en_US: `,` groups thousands.
//!
//! Anything else the class is asked for - `formattingContext`,
//! `stringFromMeasurement:countStyle:`, and future selectors - records a ranked
//! missing-API line and answers nil, so the call site is visible in the log
//! instead of silently formatting something wrong.
use super::*;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use wineglass_objc::missing::MissingApiLog;

/// The class this model answers for.
const CLASS: &str = "NSByteCountFormatter";
/// Ranked missing-API entries echoed per first sighting of a selector.
const MISSING_SUMMARY_TOP: usize = 4;

const STYLE_FILE: i64 = 0;
const STYLE_MEMORY: i64 = 1;
const STYLE_DECIMAL: i64 = 2;
const STYLE_BINARY: i64 = 3;

/// `NSByteCountFormatterUnits` values from the header.
const UNITS_DEFAULT: u64 = 0;
const USE_BYTES: u64 = 1 << 0;
const USE_KB: u64 = 1 << 1;
const USE_MB: u64 = 1 << 2;
const USE_GB: u64 = 1 << 3;
const USE_TB: u64 = 1 << 4;
const USE_PB: u64 = 1 << 5;
const USE_EB: u64 = 1 << 6;
const USE_ZB: u64 = 1 << 7;
/// `UseYBOrHigher` is a range, `0x0FF << 8`, not a single bit.
const USE_YB_OR_HIGHER: u64 = 0x0FF << 8;

/// Unit names, smallest first, paired with the option bit that allows them.
/// `bytes` is spelled out because Apple documents it that way; the prefixed
/// units use the documented `KB`/`MB`/`GB` spelling.
const UNITS: [(&str, u64); 9] = [
    ("bytes", USE_BYTES),
    ("KB", USE_KB),
    ("MB", USE_MB),
    ("GB", USE_GB),
    ("TB", USE_TB),
    ("PB", USE_PB),
    ("EB", USE_EB),
    ("ZB", USE_ZB),
    ("YB", USE_YB_OR_HIGHER),
];

/// Formatting switches, matching the class's documented properties.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Settings {
    pub count_style: i64,
    pub allowed_units: u64,
    pub includes_unit: bool,
    pub includes_count: bool,
    pub includes_actual_byte_count: bool,
    pub adaptive: bool,
    pub zero_pads_fraction_digits: bool,
    pub allows_nonnumeric_formatting: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            count_style: STYLE_FILE,
            allowed_units: UNITS_DEFAULT,
            includes_unit: true,
            includes_count: true,
            includes_actual_byte_count: false,
            adaptive: true,
            zero_pads_fraction_digits: false,
            allows_nonnumeric_formatting: true,
        }
    }
}

impl Settings {
    /// Whether `index` into [`UNITS`] may be used. `UseDefault` allows the
    /// platform default set, which is every unit.
    fn allows_unit(&self, index: usize) -> bool {
        if self.allowed_units == UNITS_DEFAULT {
            return true;
        }
        self.allowed_units & UNITS[index].1 != 0
    }

    /// Bytes per kilo for this count style. File and memory are documented as
    /// platform-specific aliases; the only published mapping (macOS 10.8) is
    /// file = decimal, memory = binary.
    fn base(&self) -> f64 {
        match self.count_style {
            STYLE_MEMORY | STYLE_BINARY => 1024.0,
            _ => 1000.0,
        }
    }
}

/// `,` grouping for the integer part, en_US style.
fn group_thousands(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (position, digit) in digits.chars().enumerate() {
        if position > 0 && (digits.len() - position) % 3 == 0 {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// Rounds `value` to `digits` fraction digits, half away from zero, and renders
/// it with grouping. Trailing fraction zeros are kept only when `keep_zeros`.
fn render_value(value: f64, digits: usize, keep_zeros: bool) -> String {
    let negative = value < 0.0;
    let magnitude = value.abs();
    let scale = 10u64.pow(digits as u32);
    let scaled = (magnitude * scale as f64 + 0.5).floor() as u64;
    let integer = scaled / scale;
    let fraction = scaled % scale;
    let mut text = group_thousands(integer);
    if digits > 0 && (keep_zeros || fraction != 0) {
        let mut frac = format!("{fraction:0width$}", width = digits);
        if !keep_zeros {
            let trimmed = frac.trim_end_matches('0').to_string();
            frac = trimmed;
        }
        if !frac.is_empty() {
            text.push('.');
            text.push_str(&frac);
        }
    }
    if negative && scaled != 0 {
        text.insert(0, '-');
    }
    text
}

/// Fraction digits the adaptive algorithm uses for `unit` index. Documented as
/// 0 for bytes and KB, 1 for MB, 2 for GB and above.
fn adaptive_digits(unit: usize) -> usize {
    match unit {
        0 | 1 => 0,
        2 => 1,
        _ => 2,
    }
}

/// Fraction digits that give at least three significant digits, the documented
/// non-adaptive behaviour. Values in a unit are below its base, so this stays
/// small; the cap only guards absurd inputs.
fn significant_digits(value: f64) -> usize {
    if value >= 100.0 || value <= 0.0 {
        0
    } else if value >= 10.0 {
        1
    } else {
        2
    }
}

/// Renders `count` bytes with `settings`. Pure: no guest state, no I/O.
pub(crate) fn format_byte_count(count: i64, settings: &Settings) -> String {
    let base = settings.base();
    let magnitude = (count as f64).abs();
    // Largest allowed unit whose value is at least one; if every allowed unit
    // would be fractional, the smallest allowed unit carries the fraction.
    let mut unit = 0;
    let mut found = false;
    for index in (0..UNITS.len()).rev() {
        if settings.allows_unit(index) && magnitude >= base.powi(index as i32) {
            unit = index;
            found = true;
            break;
        }
    }
    if !found {
        unit = (0..UNITS.len())
            .find(|index| settings.allows_unit(*index))
            .unwrap_or(0);
    }
    let mut value = (count as f64) / base.powi(unit as i32);
    let mut digits = if settings.adaptive {
        adaptive_digits(unit)
    } else {
        significant_digits(value.abs())
    };
    // A count that rounds up to the next allowed unit must not render as
    // e.g. `1000 KB`; promote and recompute (Apple leaves this edge undocumented).
    while unit + 1 < UNITS.len() && settings.allows_unit(unit + 1) {
        let scale = 10u64.pow(digits as u32) as f64;
        let rounded = (value.abs() * scale + 0.5).floor();
        if rounded < base * scale {
            break;
        }
        unit += 1;
        value = (count as f64) / base.powi(unit as i32);
        digits = if settings.adaptive {
            adaptive_digits(unit)
        } else {
            significant_digits(value.abs())
        };
    }
    // `zeroPadsFractionDigits` only pads within the adaptive algorithm's fixed
    // digit count. Without `adaptive` the rule is "at least three significant
    // digits", so the computed digits are always shown in full: 1.5 KB is
    // `1.50 KB`, not `1.5 KB` ([`isAdaptive`] doc above).
    let keep_zeros =
        (settings.zero_pads_fraction_digits && settings.adaptive) || !settings.adaptive;
    // `bytes` is the one unit Apple spells singular for a count of one: the
    // reference implementation renders 1 and -1 through a distinct `.byte`
    // unit (<https://github.com/swiftlang/swift-corelibs-foundation/blob/main/Sources/Foundation/ByteCountFormatter.swift>).
    let unit_name = if unit == 0 && count.unsigned_abs() == 1 {
        "byte"
    } else {
        UNITS[unit].0
    };
    let mut out = String::new();
    if settings.includes_count {
        out.push_str(&render_value(value, digits, keep_zeros));
    }
    if settings.includes_unit {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(unit_name);
    }
    if settings.includes_actual_byte_count && settings.includes_count && settings.includes_unit {
        let exact = group_thousands(count.unsigned_abs());
        let plural = if count.unsigned_abs() == 1 { "" } else { "s" };
        out.push_str(&format!(" ({exact} byte{plural})"));
    }
    out
}

/// Live settings per formatter object handle. The defaults are also the value a
/// freshly `alloc`ed instance reports, so an object that never sees `-init`
/// still formats like one that did.
fn settings_by_object() -> &'static Mutex<HashMap<u64, Settings>> {
    static MAP: OnceLock<Mutex<HashMap<u64, Settings>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn settings_for(object: u64) -> Settings {
    let map = settings_by_object()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    map.get(&object).copied().unwrap_or_default()
}

fn update_settings(object: u64, change: impl FnOnce(&mut Settings)) {
    let mut map = settings_by_object()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    change(map.entry(object).or_default());
}

fn missing_log() -> &'static Mutex<MissingApiLog> {
    static LOG: OnceLock<Mutex<MissingApiLog>> = OnceLock::new();
    LOG.get_or_init(|| Mutex::new(MissingApiLog::new()))
}

/// Records a selector this model does not answer and, on first sighting, emits
/// the ranked missing-API line the runtime uses everywhere else.
fn note_missing(sel: &str, a: &StubArgs<'_>) {
    let mut log = missing_log()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let first = log.record_selector(Some(CLASS), sel, false, a.on_main_thread, a.call_site);
    if first {
        let summary = log.summary(MISSING_SUMMARY_TOP).replace('\n', " | ");
        eprintln!("[wineglass:missing-api] {summary}");
    }
}

/// Class-side selectors. `+stringFromByteCount:countStyle:` is documented to
/// format without an `NSNumber`, i.e. with the class's default switches overridden
/// by the given style.
pub(super) fn class_message(
    g: &mut FrameworkState,
    cls_name: &str,
    sel: &str,
    a: &StubArgs<'_>,
) -> Option<StubOutcome> {
    if cls_name != CLASS {
        return None;
    }
    let value = match sel {
        "stringFromByteCount:countStyle:" => {
            let count = a.args[2] as i64;
            let settings = Settings {
                count_style: a.args[3] as i64,
                ..Settings::default()
            };
            g.ns_string(format_byte_count(count, &settings))
        }
        // Documented API (iOS 13+) that needs `NSMeasurement`, which this layer
        // does not model: real, so record it rather than answering a number.
        "stringFromMeasurement:countStyle:" => {
            note_missing(sel, a);
            0
        }
        _ => return None,
    };
    Some(StubOutcome::Return(value))
}

/// Instance-side selectors for a live `NSByteCountFormatter`.
pub(super) fn instance_message(
    g: &mut FrameworkState,
    receiver: u64,
    sel: &str,
    a: &StubArgs<'_>,
    _mem: &mut GuestMemory,
) -> Option<StubOutcome> {
    if g.objc.object_class(receiver) != Some(CLASS) {
        return None;
    }
    let value = match sel {
        // Defaults are the documented ones; `-init` keeps the receiver.
        "init" => {
            update_settings(receiver, |_| {});
            receiver
        }
        "stringFromByteCount:" => {
            let settings = settings_for(receiver);
            g.ns_string(format_byte_count(a.args[2] as i64, &settings))
        }
        "countStyle" => settings_for(receiver).count_style as u64,
        "setCountStyle:" => {
            let style = a.args[2] as i64;
            update_settings(receiver, |settings| settings.count_style = style);
            0
        }
        "allowedUnits" => settings_for(receiver).allowed_units,
        "setAllowedUnits:" => {
            let units = a.args[2];
            update_settings(receiver, |settings| settings.allowed_units = units);
            0
        }
        "includesUnit" => u64::from(settings_for(receiver).includes_unit),
        "setIncludesUnit:" => {
            let include = a.args[2] != 0;
            update_settings(receiver, |settings| settings.includes_unit = include);
            0
        }
        "includesCount" => u64::from(settings_for(receiver).includes_count),
        "setIncludesCount:" => {
            let include = a.args[2] != 0;
            update_settings(receiver, |settings| settings.includes_count = include);
            0
        }
        "includesActualByteCount" => u64::from(settings_for(receiver).includes_actual_byte_count),
        "setIncludesActualByteCount:" => {
            let include = a.args[2] != 0;
            update_settings(receiver, |settings| {
                settings.includes_actual_byte_count = include
            });
            0
        }
        // Swift surfaces `isAdaptive`; the Objective-C property answers to both.
        "adaptive" | "isAdaptive" => u64::from(settings_for(receiver).adaptive),
        "setAdaptive:" => {
            let adaptive = a.args[2] != 0;
            update_settings(receiver, |settings| settings.adaptive = adaptive);
            0
        }
        "zeroPadsFractionDigits" => u64::from(settings_for(receiver).zero_pads_fraction_digits),
        "setZeroPadsFractionDigits:" => {
            let pads = a.args[2] != 0;
            update_settings(receiver, |settings| {
                settings.zero_pads_fraction_digits = pads
            });
            0
        }
        "allowsNonnumericFormatting" => {
            u64::from(settings_for(receiver).allows_nonnumeric_formatting)
        }
        "setAllowsNonnumericFormatting:" => {
            let allows = a.args[2] != 0;
            update_settings(receiver, |settings| {
                settings.allows_nonnumeric_formatting = allows
            });
            0
        }
        // Documented property this layer does not model (it selects a
        // grammatical context, which needs locale tables).
        "formattingContext" | "setFormattingContext:" => {
            note_missing(sel, a);
            0
        }
        _ => return None,
    };
    Some(StubOutcome::Return(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(style: i64) -> Settings {
        Settings {
            count_style: style,
            ..Settings::default()
        }
    }

    /// The documented core: decimal/binary ratios and default switches.
    #[test]
    fn documented_count_styles_render_the_published_ratios() {
        assert_eq!(format_byte_count(1000, &settings(STYLE_DECIMAL)), "1 KB");
        assert_eq!(format_byte_count(1024, &settings(STYLE_BINARY)), "1 KB");
        // 1000 bytes is below one binary kilobyte, so it stays in bytes, and the
        // count is grouped like every other number this formatter emits - Apple's
        // own example spells 722842 out as `722,842` ([`Settings`] doc above).
        assert_eq!(
            format_byte_count(1000, &settings(STYLE_BINARY)),
            "1,000 bytes"
        );
        assert_eq!(
            format_byte_count(999, &settings(STYLE_DECIMAL)),
            "999 bytes"
        );
        assert_eq!(
            format_byte_count(1_000_000, &settings(STYLE_DECIMAL)),
            "1 MB"
        );
        assert_eq!(
            format_byte_count(1_048_576, &settings(STYLE_BINARY)),
            "1 MB"
        );
        // File and memory alias decimal and binary (only documented mapping).
        assert_eq!(format_byte_count(1000, &settings(STYLE_FILE)), "1 KB");
        assert_eq!(format_byte_count(1024, &settings(STYLE_MEMORY)), "1 KB");
        // 1000 bytes stays below a binary KB here too, grouped like every count.
        assert_eq!(
            format_byte_count(1000, &settings(STYLE_MEMORY)),
            "1,000 bytes"
        );
    }

    /// Apple's own example string for `includesActualByteCount`.
    #[test]
    fn actual_byte_count_matches_the_documented_example() {
        let s = Settings {
            count_style: STYLE_DECIMAL,
            includes_actual_byte_count: true,
            ..Settings::default()
        };
        assert_eq!(format_byte_count(722_842, &s), "723 KB (722,842 bytes)");
        // The parenthetical is suppressed when the unit or count is dropped.
        let s = Settings {
            includes_unit: false,
            ..s
        };
        assert_eq!(format_byte_count(722_842, &s), "723");
        let s = Settings {
            includes_unit: true,
            includes_actual_byte_count: true,
            ..s
        };
        assert_eq!(format_byte_count(722_842, &s), "723 KB (722,842 bytes)");
        // Singular byte count in the parenthetical.
        assert_eq!(
            format_byte_count(
                1000,
                &Settings {
                    includes_actual_byte_count: true,
                    ..settings(STYLE_DECIMAL)
                }
            ),
            "1 KB (1,000 bytes)"
        );
        assert_eq!(
            format_byte_count(
                1,
                &Settings {
                    includes_actual_byte_count: true,
                    ..Settings::default()
                }
            ),
            "1 byte (1 byte)"
        );
    }

    /// `isAdaptive` doc: 0 fraction digits for bytes and KB, 1 for MB, 2 for GB
    /// and above. `zeroPadsFractionDigits` keeps the trailing zero.
    #[test]
    fn adaptive_fraction_digits_and_zero_padding_follow_the_documentation() {
        let gb = 1_000_000_000u64 as i64;
        // 1.19 GB stays 1.19 GB; 1.2 GB loses the trailing zero by default.
        assert_eq!(
            format_byte_count(1_190_000_000, &settings(STYLE_DECIMAL)),
            "1.19 GB"
        );
        assert_eq!(
            format_byte_count(1_200_000_000, &settings(STYLE_DECIMAL)),
            "1.2 GB"
        );
        let padded = Settings {
            zero_pads_fraction_digits: true,
            ..settings(STYLE_DECIMAL)
        };
        assert_eq!(format_byte_count(1_190_000_000, &padded), "1.19 GB");
        assert_eq!(format_byte_count(1_200_000_000, &padded), "1.20 GB");
        assert_eq!(format_byte_count(gb, &padded), "1.00 GB");
        // MB takes one fraction digit.
        assert_eq!(
            format_byte_count(1_500_000, &settings(STYLE_DECIMAL)),
            "1.5 MB"
        );
        // KB takes none, so 1500 bytes rounds to 2 KB rather than 1.5 KB.
        assert_eq!(format_byte_count(1500, &settings(STYLE_DECIMAL)), "2 KB");
        // Without adaptive, three significant digits appear.
        let plain = Settings {
            adaptive: false,
            ..settings(STYLE_DECIMAL)
        };
        assert_eq!(format_byte_count(1500, &plain), "1.50 KB");
        assert_eq!(format_byte_count(1_500_000, &plain), "1.50 MB");
    }

    /// `includesCount`/`includesUnit` documented interaction, plus the
    /// complement this model chose.
    #[test]
    fn count_and_unit_switches_follow_the_documented_example() {
        let count_only = Settings {
            includes_unit: false,
            ..settings(STYLE_DECIMAL)
        };
        assert_eq!(format_byte_count(722_842, &count_only), "723");
        let unit_only = Settings {
            includes_count: false,
            ..settings(STYLE_DECIMAL)
        };
        assert_eq!(format_byte_count(722_842, &unit_only), "KB");
        let neither = Settings {
            includes_count: false,
            includes_unit: false,
            ..settings(STYLE_DECIMAL)
        };
        assert_eq!(format_byte_count(722_842, &neither), "");
    }

    /// `allowedUnits` restricts the unit used, including a forced unit larger
    /// than the value and a forced unit smaller than the value.
    #[test]
    fn allowed_units_restrict_the_rendered_unit() {
        let mb_only = Settings {
            allowed_units: USE_MB,
            ..settings(STYLE_DECIMAL)
        };
        assert_eq!(format_byte_count(5_500_000, &mb_only), "5.5 MB");
        // 1500 bytes cannot reach MB, so the forced unit carries the value - and
        // the adaptive rule's single MB fraction digit rounds it away, which is
        // the same `0 MB` real formatters report for a forced larger unit
        // (<https://github.com/barnardn/NSByteCountFormatterPlayground>).
        assert_eq!(format_byte_count(1500, &mb_only), "0 MB");
    }
}
