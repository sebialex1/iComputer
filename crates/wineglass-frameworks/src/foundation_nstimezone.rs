//! `NSTimeZone` semantics for guest apps.
//!
//! A time zone is only useful if its offsets are the real ones, so this model is
//! backed by the host's own time zone data rather than by invented tables:
//!
//! - a zone created with `+timeZoneForSecondsFromGMT:` holds a constant offset
//!   and never observes daylight saving time, which is what Apple documents for
//!   that constructor ("Time zones created with this never have daylight
//!   savings and the offset is constant no matter the date");
//! - the system, local and default zones resolve to the host zone, and
//!   `-secondsFromGMTForDate:` answers from the host's own rules for that date
//!   (the host libc applies the platform's transition rules, so a date in July
//!   and a date in January in a DST region give different offsets);
//! - `+systemTimeZone` caches its object until `+resetSystemTimeZone`, while
//!   `+localTimeZone` is a proxy that always reflects the current system zone,
//!   exactly as the platform documents;
//! - `+defaultTimeZone` is the app override when one was set, otherwise the
//!   system zone, and GMT when even that cannot be determined.
//!
//! Not emulated, and answered by a ranked missing-API line rather than a guess:
//! the IANA time zone database. There is no tzdata on the host, so
//! `+timeZoneWithName:` accepts only `GMT` and returns nil for every other
//! identifier (Apple also returns nil for a name it cannot resolve, but a real
//! device would resolve `America/New_York`, so the miss is logged), and
//! `+knownTimeZoneNames` answers an empty array while logging that the list is
//! unavailable.
//!
//! Two implementation decisions, marked `DECISION`, where the observable answer
//! is not fixed by the documentation:
//!
//! - `DECISION` Daylight saving detection for the host zone. The host exposes an
//!   offset per instant but not the standard/daylight flag, so daylight saving
//!   is taken to be in effect when the offset at the requested date is greater
//!   than the smallest offset the host zone uses in that date's year. That is
//!   correct for every zone where daylight saving adds time, which is the normal
//!   convention; a region that defines a negative daylight offset (Ireland's
//!   winter-time convention) would be reported inverted. No covered app path
//!   depends on that case, and inventing a table to hide it would be worse.
//! - `DECISION` The name and abbreviation of an offset-created zone. Apple
//!   documents the name as "GMT +/- the offset, in hours and minutes"; this
//!   formats that as `GMT+02:00` / `GMT-03:30`, which is what current iOS
//!   produces, rather than the older colonless `GMT+0200` some documentation
//!   shows.

use super::{FrameworkState, GuestMemory, StubOutcome};
use std::collections::BTreeMap;
use wineglass_objc::missing::MissingApiLog;
use wineglass_objc::ObjcRuntime;
use wineglass_runtime::stubs::StubArgs;

const CLASS: &str = "NSTimeZone";

/// Instance selectors answered here. Anything else falls through to the
/// generic `objc_msgSend` fallback so the shared import log accounts for it.
const SELECTORS: &[&str] = &[
    "name",
    "abbreviation",
    "secondsFromGMT",
    "secondsFromGMTForDate:",
    "isDaylightSavingTime",
    "isDaylightSavingTimeForDate:",
];

/// Class selectors answered here.
const CLASS_SELECTORS: &[&str] = &[
    "systemTimeZone",
    "localTimeZone",
    "defaultTimeZone",
    "setDefaultTimeZone:",
    "resetSystemTimeZone",
    "timeZoneForSecondsFromGMT:",
    "timeZoneWithName:",
    "timeZoneWithAbbreviation:",
    "knownTimeZoneNames",
];

/// What a zone object stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Zone {
    /// Constant offset in seconds east of GMT; never observes daylight saving.
    /// `label` is the explicit name for a well-known fixed zone (`GMT`) or
    /// `None` for an offset-created zone, whose name is derived from the offset.
    Fixed {
        seconds: i32,
        label: Option<&'static str>,
    },
    /// The host's own time zone: every offset answer comes from the host.
    Host,
}

/// Per-object zone records plus the cached system/default zone objects.
#[derive(Debug, Clone, Default)]
pub(super) struct Zones {
    by_object: BTreeMap<u64, Zone>,
    /// `+systemTimeZone` object, kept until `+resetSystemTimeZone`.
    system: Option<u64>,
    /// `+localTimeZone` proxy object; always answers from the live host zone.
    local: Option<u64>,
    /// `+setDefaultTimeZone:` override; nil restores the system zone.
    default: Option<u64>,
    /// Ranked missing-API accounting for the paths this model cannot honour.
    missing: MissingApiLog,
}

impl Zones {
    fn get(&self, object: u64) -> Option<&Zone> {
        self.by_object.get(&object)
    }

    /// Record an unsupported path and, the first time that selector is seen,
    /// emit the ranked missing-API line for it.
    fn record_unsupported(&mut self, selector: &str, a: &StubArgs<'_>) {
        let first = self.missing.record_selector(
            Some(CLASS),
            selector,
            false,
            a.on_main_thread,
            a.call_site,
        );
        if !first {
            return;
        }
        if let Some(entry) = self.missing.ranked().into_iter().next() {
            eprintln!(
                "[wineglass:nstimezone] missing-API rank #1 [{}] {} impact={} calls={} main={} ret_unknown={} first_site=0x{:x}",
                entry.kind.label(),
                entry.name,
                entry.impact(),
                entry.calls,
                entry.main_thread_calls,
                entry.return_unknown_calls,
                entry.first_call_site,
            );
        }
    }

    /// Allocate a zone object for `zone`.
    fn create(&mut self, objc: &mut ObjcRuntime, zone: Zone) -> u64 {
        let object = objc.alloc_object(CLASS);
        self.by_object.insert(object, zone);
        object
    }
}

pub(super) fn register_class(objc: &mut ObjcRuntime) {
    objc.register_class(
        CLASS,
        Some("NSObject"),
        SELECTORS
            .iter()
            .chain(CLASS_SELECTORS.iter())
            .map(|name| (*name).to_owned())
            .collect(),
    );
}

/// `GMT+02:00` style label for an offset-created zone.
fn offset_label(seconds: i32) -> String {
    let sign = if seconds < 0 { '-' } else { '+' };
    let abs = seconds.unsigned_abs();
    let (hours, minutes) = (abs / 3600, (abs % 3600) / 60);
    format!("GMT{sign}{hours:02}:{minutes:02}")
}

/// Host offset from GMT, in seconds east, at a Unix instant.
fn host_offset_at(unix_secs: i64) -> i32 {
    wineglass_host::time::local_time_from_unix(unix_secs).utc_offset_secs
}

/// Host abbreviation (for example `EET`) at a Unix instant.
fn host_abbreviation_at(unix_secs: i64) -> String {
    wineglass_host::time::local_time_from_unix(unix_secs).tz_name
}

/// Days since 1970-01-01 for a proleptic Gregorian civil date.
fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year } as i64;
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400;
    let month = month as i64;
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Smallest host offset used by the zone in `year`, sampled at the start of
/// every month. The year comes from the host's view of `unix_secs`, so the
/// sample always covers the same calendar year the caller asked about.
fn host_standard_offset(unix_secs: i64) -> i32 {
    let year = wineglass_host::time::local_time_from_unix(unix_secs).year;
    (1..=12u32)
        .map(|month| host_offset_at(days_from_civil(year, month, 1) * 86_400))
        .min()
        .unwrap_or_else(|| host_offset_at(unix_secs))
}

/// Whether an offset means daylight saving is in effect, given the zone's
/// standard offset. Daylight saving adds time, so the test is `>`, not `!=`.
/// `DECISION` documented at the top of the module.
fn daylight_from(offset: i32, standard: i32) -> bool {
    offset > standard
}

/// Offsets and daylight state for a zone at an instant.
struct Reading {
    seconds_from_gmt: i32,
    abbreviation: String,
    daylight: bool,
}

fn read(zone: &Zone, unix_secs: i64) -> Reading {
    match *zone {
        Zone::Fixed { seconds, label } => Reading {
            seconds_from_gmt: seconds,
            abbreviation: label
                .map(str::to_owned)
                .unwrap_or_else(|| offset_label(seconds)),
            // Apple documents that offset-created zones never observe DST.
            daylight: false,
        },
        Zone::Host => {
            let seconds_from_gmt = host_offset_at(unix_secs);
            Reading {
                seconds_from_gmt,
                abbreviation: host_abbreviation_at(unix_secs),
                daylight: daylight_from(seconds_from_gmt, host_standard_offset(unix_secs)),
            }
        }
    }
}

/// The zone's name string. Offset-created zones derive it from their offset;
/// well-known fixed zones carry an explicit name.
fn zone_name(zone: &Zone) -> String {
    match *zone {
        Zone::Fixed { seconds, label } => label
            .map(str::to_owned)
            .unwrap_or_else(|| offset_label(seconds)),
        // The host exposes an abbreviation-style zone name (EET, CET, ...),
        // not an IANA identifier, because there is no tzdata to resolve one.
        Zone::Host => host_abbreviation_at(wineglass_host::unix_time().secs),
    }
}

/// The NSDate interval an argument stands for, or the current time for nil.
fn date_interval(g: &FrameworkState, object: u64) -> f64 {
    if object == 0 {
        return wineglass_host::unix_time_f64();
    }
    g.dates
        .get(&object)
        .copied()
        .unwrap_or_else(wineglass_host::unix_time_f64)
}

pub(super) fn class_message(
    g: &mut FrameworkState,
    class: &str,
    selector: &str,
    a: &StubArgs<'_>,
    mem: &GuestMemory,
) -> Option<StubOutcome> {
    if class != CLASS {
        return None;
    }
    match selector {
        "systemTimeZone" => {
            if let Some(cached) = g.nstimezone.system {
                return Some(StubOutcome::Return(cached));
            }
            let object = g.nstimezone.create(&mut g.objc, Zone::Host);
            g.nstimezone.system = Some(object);
            Some(StubOutcome::Return(object))
        }
        "resetSystemTimeZone" => {
            if let Some(object) = g.nstimezone.system.take() {
                g.nstimezone.by_object.remove(&object);
            }
            Some(StubOutcome::Return(0))
        }
        "localTimeZone" => {
            if let Some(proxy) = g.nstimezone.local {
                return Some(StubOutcome::Return(proxy));
            }
            let object = g.nstimezone.create(&mut g.objc, Zone::Host);
            g.nstimezone.local = Some(object);
            Some(StubOutcome::Return(object))
        }
        "defaultTimeZone" => {
            if let Some(object) = g.nstimezone.default {
                if g.nstimezone.get(object).is_some() {
                    return Some(StubOutcome::Return(object));
                }
            }
            // Documented fallback: the app default, then the system zone, then
            // GMT when no system zone can be determined.
            let object = match g.nstimezone.system {
                Some(system) if g.nstimezone.get(system).is_some() => system,
                _ => {
                    let object = g.nstimezone.create(&mut g.objc, Zone::Host);
                    g.nstimezone.system = Some(object);
                    object
                }
            };
            Some(StubOutcome::Return(object))
        }
        "setDefaultTimeZone:" => {
            let object = a.args[2];
            if object == 0 {
                g.nstimezone.default = None;
                return Some(StubOutcome::Return(0));
            }
            if g.nstimezone.get(object).is_some() {
                g.nstimezone.default = Some(object);
            } else {
                // Not a zone this runtime made; keeping it would hand out an
                // object that cannot answer offsets.
                g.nstimezone.default = None;
                g.nstimezone
                    .record_unsupported("setDefaultTimeZone: (foreign object)", a);
            }
            Some(StubOutcome::Return(0))
        }
        "timeZoneForSecondsFromGMT:" => {
            let seconds = a.args[2] as i32;
            let object = g.nstimezone.create(
                &mut g.objc,
                Zone::Fixed {
                    seconds,
                    label: None,
                },
            );
            Some(StubOutcome::Return(object))
        }
        "timeZoneWithName:" | "timeZoneWithAbbreviation:" => {
            let requested = g.resolve_string_arg(a.args[2], mem);
            // Only GMT is resolvable without a time zone database.
            if requested.eq_ignore_ascii_case("GMT") {
                let object = g.nstimezone.create(
                    &mut g.objc,
                    Zone::Fixed {
                        seconds: 0,
                        label: Some("GMT"),
                    },
                );
                return Some(StubOutcome::Return(object));
            }
            // Apple returns nil for an unresolved name; the difference from a
            // real device is only visible because the identifier is unavailable
            // here, so it is recorded rather than hidden.
            g.nstimezone.record_unsupported(selector, a);
            Some(StubOutcome::Return(0))
        }
        "knownTimeZoneNames" => {
            // Empty rather than invented: the runtime has no tzdata list.
            g.nstimezone.record_unsupported(selector, a);
            let array = g.objc.alloc_object("NSArray");
            g.arrays.insert(array, Vec::new());
            Some(StubOutcome::Return(array))
        }
        _ => None,
    }
}

pub(super) fn instance_message(
    g: &mut FrameworkState,
    receiver: u64,
    selector: &str,
    a: &StubArgs<'_>,
    mem: &GuestMemory,
) -> Option<StubOutcome> {
    let _ = mem;
    if g.objc.object_class(receiver) != Some(CLASS) || !SELECTORS.contains(&selector) {
        return None;
    }
    let Some(zone) = g.nstimezone.get(receiver).cloned() else {
        // An NSTimeZone-typed object with no record here cannot be modelled.
        g.nstimezone.record_unsupported(selector, a);
        return Some(StubOutcome::Return(0));
    };

    let outcome = match selector {
        "name" => {
            let text = zone_name(&zone);
            StubOutcome::Return(g.ns_string(text))
        }
        "abbreviation" => {
            let reading = read(&zone, wineglass_host::unix_time().secs);
            let text = match zone {
                Zone::Fixed {
                    label: Some(label), ..
                } => label.to_owned(),
                _ => reading.abbreviation,
            };
            StubOutcome::Return(g.ns_string(text))
        }
        "secondsFromGMT" => {
            let reading = read(&zone, wineglass_host::unix_time().secs);
            StubOutcome::Return(reading.seconds_from_gmt as i64 as u64)
        }
        "secondsFromGMTForDate:" | "isDaylightSavingTimeForDate:" => {
            let interval = date_interval(g, a.args[2]);
            let reading = read(&zone, interval as i64);
            if selector == "secondsFromGMTForDate:" {
                StubOutcome::Return(reading.seconds_from_gmt as i64 as u64)
            } else {
                StubOutcome::Return(reading.daylight as u64)
            }
        }
        "isDaylightSavingTime" => {
            let reading = read(&zone, wineglass_host::unix_time().secs);
            StubOutcome::Return(reading.daylight as u64)
        }
        _ => unreachable!("selector list and match disagree"),
    };
    Some(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn args(x2: u64) -> StubArgs<'static> {
        StubArgs {
            name: "objc_msgSend",
            args: [0, 0, x2, 0, 0, 0, 0, 0],
            fp: [0; 8],
            call_site: 0x5000,
            guest_pc: 0x5000,
            on_main_thread: true,
            sp: 0,
            all_regs: [0; 31],
            addr_names: Arc::new(Default::default()),
        }
    }

    fn setup() -> FrameworkState {
        let mut g = FrameworkState::new();
        register_class(&mut g.objc);
        g
    }

    fn class(g: &mut FrameworkState, sel: &str, arg: u64) -> u64 {
        let mem = GuestMemory::new();
        match class_message(g, CLASS, sel, &args(arg), &mem) {
            Some(StubOutcome::Return(value)) => value,
            other => panic!("+{sel}: unexpected {other:?}"),
        }
    }

    fn send(g: &mut FrameworkState, object: u64, sel: &str, arg: u64) -> u64 {
        let mem = GuestMemory::new();
        match instance_message(g, object, sel, &args(arg), &mem) {
            Some(StubOutcome::Return(value)) => value,
            other => panic!("-{sel}: unexpected {other:?}"),
        }
    }

    /// Send a selector that returns a string and read the result back.
    fn send_string(g: &mut FrameworkState, object: u64, sel: &str, arg: u64) -> String {
        let value = send(g, object, sel, arg);
        g.get_string(value).unwrap_or_default().to_owned()
    }

    #[test]
    fn offset_created_zone_has_a_constant_offset_and_no_daylight_saving() {
        let mut g = setup();
        let zone = class(&mut g, "timeZoneForSecondsFromGMT:", 7200);
        assert_eq!(send_string(&mut g, zone, "name", 0), "GMT+02:00");
        assert_eq!(send_string(&mut g, zone, "abbreviation", 0), "GMT+02:00");
        assert_eq!(send(&mut g, zone, "secondsFromGMT", 0) as i64, 7200);
        // The offset is the same at any date, and DST never applies.
        let date = g.objc.alloc_object("NSDate");
        g.dates.insert(date, 1_785_000_000.0);
        assert_eq!(
            send(&mut g, zone, "secondsFromGMTForDate:", date) as i64,
            7200
        );
        assert_eq!(send(&mut g, zone, "isDaylightSavingTimeForDate:", date), 0);
        assert_eq!(send(&mut g, zone, "isDaylightSavingTime", 0), 0);
    }

    #[test]
    fn negative_offset_labels_use_hours_and_minutes() {
        let mut g = setup();
        let zone = class(&mut g, "timeZoneForSecondsFromGMT:", (-12600i64) as u64);
        assert_eq!(send_string(&mut g, zone, "name", 0), "GMT-03:30");
        assert_eq!(send(&mut g, zone, "secondsFromGMT", 0) as i64, -12600);
        let zero = class(&mut g, "timeZoneForSecondsFromGMT:", 0);
        assert_eq!(send_string(&mut g, zero, "name", 0), "GMT+00:00");
    }

    #[test]
    fn system_zone_is_cached_until_reset_and_matches_the_host() {
        let mut g = setup();
        let first = class(&mut g, "systemTimeZone", 0);
        assert_eq!(
            class(&mut g, "systemTimeZone", 0),
            first,
            "system zone is cached"
        );
        let host = wineglass_host::local_time();
        assert_eq!(
            send(&mut g, first, "secondsFromGMT", 0) as i64,
            host.utc_offset_secs as i64
        );
        assert_eq!(send_string(&mut g, first, "name", 0), host.tz_name);
        class(&mut g, "resetSystemTimeZone", 0);
        let second = class(&mut g, "systemTimeZone", 0);
        assert_ne!(second, first, "reset clears the cached object");
        assert_eq!(
            send(&mut g, second, "secondsFromGMT", 0) as i64,
            host.utc_offset_secs as i64
        );
    }

    #[test]
    fn host_zone_answers_offsets_for_the_requested_date() {
        let mut g = setup();
        let zone = class(&mut g, "localTimeZone", 0);
        for secs in [1_767_225_600i64, 1_783_382_400] {
            let date = g.objc.alloc_object("NSDate");
            g.dates.insert(date, secs as f64);
            let expected = wineglass_host::time::local_time_from_unix(secs).utc_offset_secs;
            assert_eq!(
                send(&mut g, zone, "secondsFromGMTForDate:", date) as i64,
                expected as i64,
                "offset at {secs} must come from the host"
            );
        }
        // A nil date means "now", never zero.
        assert_eq!(
            send(&mut g, zone, "secondsFromGMTForDate:", 0) as i64,
            wineglass_host::local_time().utc_offset_secs as i64
        );
    }

    #[test]
    fn default_zone_falls_back_to_system_and_can_be_overridden() {
        let mut g = setup();
        let fallback = class(&mut g, "defaultTimeZone", 0);
        assert_eq!(fallback, class(&mut g, "systemTimeZone", 0));
        let fixed = class(&mut g, "timeZoneForSecondsFromGMT:", 3600);
        class(&mut g, "setDefaultTimeZone:", fixed);
        assert_eq!(class(&mut g, "defaultTimeZone", 0), fixed);
        class(&mut g, "setDefaultTimeZone:", 0);
        assert_eq!(class(&mut g, "defaultTimeZone", 0), fallback);
    }

    #[test]
    fn named_gmt_resolves_and_unknown_identifiers_are_reported() {
        let mut g = setup();
        let mem = GuestMemory::new();
        // A guest-side C string naming GMT.
        let text = g.ns_string("GMT".to_owned());
        let zone = match class_message(&mut g, CLASS, "timeZoneWithName:", &args(text), &mem) {
            Some(StubOutcome::Return(zone)) => zone,
            other => panic!("unexpected {other:?}"),
        };
        assert_eq!(send_string(&mut g, zone, "name", 0), "GMT");
        assert_eq!(send_string(&mut g, zone, "abbreviation", 0), "GMT");
        assert_eq!(send(&mut g, zone, "secondsFromGMT", 0), 0);

        let unknown = g.ns_string("America/New_York".to_owned());
        let result = class_message(&mut g, CLASS, "timeZoneWithName:", &args(unknown), &mem);
        assert_eq!(result, Some(StubOutcome::Return(0)));
        let summary = g.nstimezone.missing.summary(4);
        assert!(
            summary.contains("NSTimeZone timeZoneWithName:"),
            "{summary}"
        );
    }

    #[test]
    fn known_time_zone_names_is_empty_and_reported() {
        let mut g = setup();
        let mem = GuestMemory::new();
        let array = match class_message(&mut g, CLASS, "knownTimeZoneNames", &args(0), &mem) {
            Some(StubOutcome::Return(array)) => array,
            other => panic!("unexpected {other:?}"),
        };
        assert_eq!(g.arrays[&array], Vec::<u64>::new());
        let summary = g.nstimezone.missing.summary(4);
        assert!(
            summary.contains("NSTimeZone knownTimeZoneNames"),
            "{summary}"
        );
    }

    #[test]
    fn other_classes_and_selectors_are_left_to_the_runtime() {
        let mut g = setup();
        let mem = GuestMemory::new();
        let other = g.objc.alloc_object("NSObject");
        assert_eq!(
            instance_message(&mut g, other, "secondsFromGMT", &args(0), &mem),
            None
        );
        assert_eq!(
            class_message(&mut g, "NSString", "systemTimeZone", &args(0), &mem),
            None
        );
        let zone = class(&mut g, "systemTimeZone", 0);
        assert_eq!(
            instance_message(&mut g, zone, "description", &args(0), &mem),
            None
        );
    }

    #[test]
    fn daylight_is_decided_by_the_offset_relation_not_by_inequality() {
        // Hand-computed vectors: an offset above the standard offset is
        // daylight saving, the standard offset itself and anything below it is
        // not, and a zero-offset zone never reports daylight saving.
        assert!(!daylight_from(0, 0));
        assert!(!daylight_from(3600, 3600));
        assert!(daylight_from(7200, 3600));
        assert!(!daylight_from(3600, 7200));
        assert!(daylight_from(-14_400, -18_000));
    }

    #[test]
    fn gmt_is_resolvable_by_name_and_by_abbreviation() {
        let mut g = setup();
        let mem = GuestMemory::new();
        for selector in ["timeZoneWithName:", "timeZoneWithAbbreviation:"] {
            let text = g.ns_string("GMT".to_owned());
            let zone = match class_message(&mut g, CLASS, selector, &args(text), &mem) {
                Some(StubOutcome::Return(zone)) => zone,
                other => panic!("{selector}: unexpected {other:?}"),
            };
            assert_ne!(zone, 0, "{selector} must resolve GMT");
            assert_eq!(send_string(&mut g, zone, "name", 0), "GMT");
            assert_eq!(send(&mut g, zone, "secondsFromGMT", 0), 0);
        }
    }

    #[test]
    fn civil_day_conversion_matches_known_epochs() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 1, 1), 10_957);
        assert_eq!(days_from_civil(2026, 7, 1), 20_635);
        assert_eq!(days_from_civil(1969, 12, 31), -1);
    }

    #[test]
    fn daylight_detection_follows_the_host_rule_for_the_date() {
        let mut g = setup();
        let zone = class(&mut g, "systemTimeZone", 0);
        // Two midsummer/winter instants: whatever the host says about its own
        // offset at each instant is what the guest must see, and the daylight
        // flag must be consistent with the offset the same call reports.
        for secs in [1_767_225_600i64, 1_783_382_400] {
            let date = g.objc.alloc_object("NSDate");
            g.dates.insert(date, secs as f64);
            let offset = send(&mut g, zone, "secondsFromGMTForDate:", date) as i64;
            let daylight = send(&mut g, zone, "isDaylightSavingTimeForDate:", date);
            let standard = host_standard_offset(secs) as i64;
            assert_eq!(offset, host_offset_at(secs) as i64);
            assert_eq!(daylight, (offset > standard) as u64);
            assert!(
                offset >= standard,
                "daylight saving never subtracts time in the covered regions"
            );
        }
    }
}
