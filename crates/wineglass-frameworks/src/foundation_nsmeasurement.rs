//! `NSMeasurement` and the `NSUnit`/`NSUnitConverterLinear` family.
//!
//! Apple models a measurement as a double value plus a unit, and converts
//! between units of the same dimension through a linear converter
//! `y = m·x + b` where `y` is in the dimension's base unit, `m` is the
//! coefficient and `b` the constant
//! (<https://developer.apple.com/documentation/foundation/unitconverterlinear>).
//! Conversion is only defined inside one dimension: `-[NSMeasurement
//! canBeConvertedToUnit:]` answers NO for a unit of another dimension, and
//! `-measurementByConvertingToUnit:` raises `invalidArgumentException` there
//! (<https://developer.apple.com/documentation/foundation/nsmeasurement/converting(to:)>).
//!
//! Covered call set:
//!
//! * `NSMeasurement`: `-initWithDoubleValue:unit:`, `-doubleValue`, `-unit`,
//!   `-canBeConvertedToUnit:`, `-measurementByConvertingToUnit:`, `-isEqual:`,
//!   `-hash`.
//! * `NSUnitConverterLinear`: `-initWithCoefficient:`,
//!   `-initWithCoefficient:constant:`, `-coefficient`, `-constant`,
//!   `-baseUnitValueFromValue:`, `-valueFromBaseUnitValue:`.
//! * `NSDimension` subclasses `NSUnitLength`, `NSUnitMass`, `NSUnitTemperature`,
//!   `NSUnitAngle`, `NSUnitDuration` and `NSUnitSpeed`, with every predefined
//!   unit those classes document, `+baseUnit` included, plus `-converter`,
//!   `-isEqual:` and `-hash` on a unit.
//!
//! Coefficients are the ones Apple publishes in each class's documentation
//! table, not values derived from SI: the difference is visible for
//! `NSUnitLength.miles` (Apple documents `1609.34`, the exact definition is
//! `1609.344`) and for `NSUnitMass.stones` (Apple documents `0.157473`, while
//! one stone is `6.35029318 kg`; the published figure looks like a
//! documentation error, but matching the published table is the only
//! defensible choice without a device to check against, so it is implemented
//! as documented and flagged here rather than silently "corrected").
//!
//! Everything here is host-independent: the caller supplies a [`Host`] for
//! object allocation and logging, which keeps the semantics unit-testable
//! without the guest runtime and keeps the integration in `lib.rs` small.
//! Unsupported selectors do not silently degrade: each new one records a
//! ranked `[wineglass:nsmeasurement]` missing-API line with a reason and
//! returns nil/0.

use std::collections::HashMap;

pub const CLASS_MEASUREMENT: &str = "NSMeasurement";
pub const CLASS_CONVERTER_LINEAR: &str = "NSUnitConverterLinear";

/// Longest number of live measurements and units this model tracks. Games use
/// measurements as transient values; the cap keeps a leak bounded and is
/// reported rather than silently ignored.
const MAX_OBJECTS: usize = 8192;

/// Services the measurement family needs from the framework host.
pub trait Host {
    /// Allocate a new guest object of `class`, returning its handle, or 0.
    fn allocate_object(&mut self, class: &str) -> u64;
    /// Registered class name of a handle, if it names an object.
    fn class_name(&self, object: u64) -> Option<String>;
    /// Emit one ranked missing-API line.
    fn log_missing(&mut self, line: &str);
}

/// What a handled selector answers. The dispatcher maps these onto the guest
/// register file: `Double` goes to `d0`, the rest to `x0`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Reply {
    Object(u64),
    Double(f64),
    Bool(bool),
    Unsigned(u64),
    Nil,
}

/// A predefined dimension unit, exactly as Apple documents it.
#[derive(Debug, Clone, Copy)]
struct UnitDef {
    class: &'static str,
    selector: &'static str,
    /// `m` in `y = m·x + b`.
    coefficient: f64,
    /// `b` in `y = m·x + b`.
    constant: f64,
}

const fn unit(
    class: &'static str,
    selector: &'static str,
    coefficient: f64,
    constant: f64,
) -> UnitDef {
    UnitDef {
        class,
        selector,
        coefficient,
        constant,
    }
}

/// Every predefined unit the covered dimensions document.
///
/// Sources: the coefficient tables on each class's Apple documentation page
/// (NSUnitLength, NSUnitMass, NSUnitTemperature, NSUnitAngle, NSUnitDuration,
/// NSUnitSpeed); see the log's Sources section for the URLs.
const UNITS: &[UnitDef] = &[
    // NSUnitLength, base unit meters.
    unit("NSUnitLength", "megameters", 1_000_000.0, 0.0),
    unit("NSUnitLength", "kilometers", 1000.0, 0.0),
    unit("NSUnitLength", "hectometers", 100.0, 0.0),
    unit("NSUnitLength", "decameters", 10.0, 0.0),
    unit("NSUnitLength", "meters", 1.0, 0.0),
    unit("NSUnitLength", "decimeters", 0.1, 0.0),
    unit("NSUnitLength", "centimeters", 0.01, 0.0),
    unit("NSUnitLength", "millimeters", 0.001, 0.0),
    unit("NSUnitLength", "micrometers", 0.000001, 0.0),
    unit("NSUnitLength", "nanometers", 1e-9, 0.0),
    unit("NSUnitLength", "picometers", 1e-12, 0.0),
    unit("NSUnitLength", "inches", 0.0254, 0.0),
    unit("NSUnitLength", "feet", 0.3048, 0.0),
    unit("NSUnitLength", "yards", 0.9144, 0.0),
    unit("NSUnitLength", "miles", 1609.34, 0.0),
    unit("NSUnitLength", "scandinavianMiles", 10_000.0, 0.0),
    unit("NSUnitLength", "lightyears", 9.461e15, 0.0),
    unit("NSUnitLength", "nauticalMiles", 1852.0, 0.0),
    unit("NSUnitLength", "fathoms", 1.8288, 0.0),
    unit("NSUnitLength", "furlongs", 201.168, 0.0),
    unit("NSUnitLength", "astronomicalUnits", 1.496e11, 0.0),
    unit("NSUnitLength", "parsecs", 3.086e16, 0.0),
    // NSUnitMass, base unit kilograms.
    unit("NSUnitMass", "kilograms", 1.0, 0.0),
    unit("NSUnitMass", "grams", 0.001, 0.0),
    unit("NSUnitMass", "decigrams", 0.0001, 0.0),
    unit("NSUnitMass", "centigrams", 0.00001, 0.0),
    unit("NSUnitMass", "milligrams", 0.000001, 0.0),
    unit("NSUnitMass", "micrograms", 1e-9, 0.0),
    unit("NSUnitMass", "nanograms", 1e-12, 0.0),
    unit("NSUnitMass", "picograms", 1e-15, 0.0),
    unit("NSUnitMass", "ounces", 0.0283495, 0.0),
    unit("NSUnitMass", "pounds", 0.453592, 0.0),
    // Apple's documented coefficient for stones; see the module docs.
    unit("NSUnitMass", "stones", 0.157473, 0.0),
    unit("NSUnitMass", "metricTons", 1000.0, 0.0),
    unit("NSUnitMass", "shortTons", 907.185, 0.0),
    unit("NSUnitMass", "carats", 0.0002, 0.0),
    unit("NSUnitMass", "ouncesTroy", 0.03110348, 0.0),
    unit("NSUnitMass", "slugs", 14.5939, 0.0),
    // NSUnitTemperature, base unit kelvin.
    unit("NSUnitTemperature", "kelvin", 1.0, 0.0),
    unit("NSUnitTemperature", "celsius", 1.0, 273.15),
    unit(
        "NSUnitTemperature",
        "fahrenheit",
        0.55555555555556,
        255.37222222222427,
    ),
    // NSUnitAngle, base unit degrees.
    unit("NSUnitAngle", "degrees", 1.0, 0.0),
    unit("NSUnitAngle", "arcMinutes", 0.016667, 0.0),
    unit("NSUnitAngle", "arcSeconds", 0.00027778, 0.0),
    unit("NSUnitAngle", "radians", 57.2958, 0.0),
    unit("NSUnitAngle", "gradians", 0.9, 0.0),
    unit("NSUnitAngle", "revolutions", 360.0, 0.0),
    // NSUnitDuration, base unit seconds.
    unit("NSUnitDuration", "seconds", 1.0, 0.0),
    unit("NSUnitDuration", "minutes", 60.0, 0.0),
    unit("NSUnitDuration", "hours", 3600.0, 0.0),
    // NSUnitSpeed, base unit meters per second.
    unit("NSUnitSpeed", "metersPerSecond", 1.0, 0.0),
    unit("NSUnitSpeed", "kilometersPerHour", 0.277778, 0.0),
    unit("NSUnitSpeed", "milesPerHour", 0.44704, 0.0),
    unit("NSUnitSpeed", "knots", 0.514444, 0.0),
];

/// The dimensions this module models. Membership decides whether two units can
/// be converted into each other.
fn is_dimension_class(class: &str) -> bool {
    UNITS.iter().any(|def| def.class == class)
}

fn unit_def(class: &str, selector: &str) -> Option<&'static UnitDef> {
    UNITS
        .iter()
        .find(|def| def.class == class && def.selector == selector)
}

/// The base unit of `class`: the unit whose converter is the identity.
fn base_unit_selector(class: &str) -> Option<&'static str> {
    UNITS
        .iter()
        .find(|def| def.class == class && def.coefficient == 1.0 && def.constant == 0.0)
        .map(|def| def.selector)
}

/// A live unit object.
#[derive(Debug, Clone, Copy, PartialEq)]
struct UnitInstance {
    dimension: &'static str,
    coefficient: f64,
    constant: f64,
    /// Which predefined unit this is, when it came from a class method.
    selector: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Measurement {
    value: f64,
    unit: u64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Converter {
    coefficient: f64,
    constant: f64,
}

#[derive(Default)]
struct State {
    units: HashMap<u64, UnitInstance>,
    /// Cached class-method singletons, keyed by (class, selector).
    singletons: HashMap<(&'static str, &'static str), u64>,
    measurements: HashMap<u64, Measurement>,
    converters: HashMap<u64, Converter>,
    missing: MissingLog,
}

/// One recorded unsupported path.
#[derive(Debug, Clone)]
struct MissingRow {
    name: String,
    calls: u64,
    first_site: u64,
    reason: &'static str,
}

#[derive(Default, Debug)]
struct MissingLog {
    rows: HashMap<String, MissingRow>,
    emitted: Vec<String>,
}

impl MissingLog {
    /// Records one hit and returns the line to emit the first time this name is
    /// seen. Rank is by call count, highest first, so the most-hit gap is #1.
    fn record(&mut self, name: &str, reason: &'static str, site: u64) -> Option<String> {
        if let Some(row) = self.rows.get_mut(name) {
            row.calls += 1;
            return None;
        }
        self.rows.insert(
            name.to_string(),
            MissingRow {
                name: name.to_string(),
                calls: 1,
                first_site: site,
                reason,
            },
        );
        let mut ranked: Vec<&MissingRow> = self.rows.values().collect();
        ranked.sort_by(|a, b| b.calls.cmp(&a.calls).then_with(|| a.name.cmp(&b.name)));
        let position = ranked.iter().position(|row| row.name == name)?;
        let row = ranked[position];
        let line = format!(
            "[wineglass:nsmeasurement] missing API #{} {} calls={} first_site=0x{:x} reason=\"{}\"",
            position + 1,
            row.name,
            row.calls,
            row.first_site,
            row.reason
        );
        self.emitted.push(line.clone());
        Some(line)
    }
}

fn state() -> &'static std::sync::Mutex<State> {
    static STATE: std::sync::OnceLock<std::sync::Mutex<State>> = std::sync::OnceLock::new();
    STATE.get_or_init(|| std::sync::Mutex::new(State::default()))
}

/// Drops every tracked object. The dispatcher calls this when a guest session
/// ends; tests call it to isolate cases.
pub fn reset() {
    let mut state = state().lock().unwrap_or_else(|poison| poison.into_inner());
    *state = State::default();
}

fn with_state<T>(f: impl FnOnce(&mut State) -> T) -> T {
    let mut state = state().lock().unwrap_or_else(|poison| poison.into_inner());
    f(&mut state)
}

fn note_missing(host: &mut impl Host, name: &str, reason: &'static str, site: u64) {
    if let Some(line) = with_state(|state| state.missing.record(name, reason, site)) {
        host.log_missing(&line);
    }
}

/// Conversions recorded so far, for tests and for the ranked report.
#[cfg(test)]
fn missing_lines() -> Vec<String> {
    with_state(|state| state.missing.emitted.clone())
}

fn convert(value: f64, from: &UnitInstance, to: &UnitInstance) -> Option<f64> {
    let base = from.coefficient * value + from.constant;
    if to.coefficient == 0.0 {
        return None;
    }
    Some((base - to.constant) / to.coefficient)
}

fn unit_for(state: &State, handle: u64) -> Option<UnitInstance> {
    state.units.get(&handle).copied()
}

/// True when two unit handles describe the same unit (same dimension and same
/// converter), which is what `isEqual:` compares.
fn same_unit(a: &UnitInstance, b: &UnitInstance) -> bool {
    a.dimension == b.dimension && a.coefficient == b.coefficient && a.constant == b.constant
}

/// Answers a class method on one of the modelled classes.
///
/// `value`/`value2` are the first two floating-point arguments as doubles,
/// `object` the first object argument; each selector uses the ones it needs.
pub fn class_message<H: Host>(
    host: &mut H,
    class: &str,
    selector: &str,
    value: f64,
    value2: f64,
    call_site: u64,
) -> Option<Reply> {
    let _ = (value, value2);
    if !is_dimension_class(class) {
        return None;
    }
    if selector == "baseUnit" {
        let base = base_unit_selector(class)?;
        let def = UNITS
            .iter()
            .find(|def| def.class == class && def.selector == base)?;
        return Some(Reply::Object(unit_singleton(host, def.class, def.selector)));
    }
    if let Some(def) = unit_def(class, selector) {
        return Some(Reply::Object(unit_singleton(host, def.class, def.selector)));
    }
    // A dimension class answers only its documented units; anything else is a
    // real gap for the guest, so record it rather than answering nil silently.
    note_missing(
        host,
        &format!("+[{class} {selector}]"),
        "predefined unit not modelled by this layer",
        call_site,
    );
    Some(Reply::Nil)
}

/// Materialises (or reuses) the object for one predefined unit.
fn unit_singleton(host: &mut impl Host, class: &'static str, selector: &'static str) -> u64 {
    if let Some(handle) = with_state(|state| state.singletons.get(&(class, selector)).copied()) {
        return handle;
    }
    let Some(def) = UNITS
        .iter()
        .find(|def| def.class == class && def.selector == selector)
    else {
        return 0;
    };
    let handle = host.allocate_object(class);
    if handle == 0 {
        return 0;
    }
    with_state(|state| {
        if state.units.len() >= MAX_OBJECTS {
            return;
        }
        state.units.insert(
            handle,
            UnitInstance {
                dimension: def.class,
                coefficient: def.coefficient,
                constant: def.constant,
                selector: Some(def.selector),
            },
        );
        state.singletons.insert((def.class, def.selector), handle);
    });
    handle
}

/// Answers an instance method on one of the modelled classes.
///
/// `value`/`value2` are the first two floating-point arguments as doubles,
/// `object` the first object argument. Returns `None` when the receiver is not
/// a class this module models, so the dispatcher keeps its normal fallback.
pub fn instance_message<H: Host>(
    host: &mut H,
    receiver: u64,
    selector: &str,
    value: f64,
    value2: f64,
    object: u64,
    call_site: u64,
) -> Option<Reply> {
    let class = host.class_name(receiver)?;
    match class.as_str() {
        CLASS_MEASUREMENT => {
            measurement_message(host, receiver, selector, value, object, call_site)
        }
        CLASS_CONVERTER_LINEAR => {
            converter_message(host, receiver, selector, value, value2, object, call_site)
        }
        other if is_dimension_class(other) => {
            dimension_message(host, receiver, selector, object, call_site)
        }
        _ => None,
    }
}

fn measurement_message(
    host: &mut impl Host,
    receiver: u64,
    selector: &str,
    value: f64,
    object: u64,
    call_site: u64,
) -> Option<Reply> {
    match selector {
        // -initWithDoubleValue:unit: stores the pair on the receiver. A nil or
        // unknown unit cannot describe a measurement, so the result is nil.
        "initWithDoubleValue:unit:" => {
            let Some(unit) = with_state(|state| unit_for(state, object)) else {
                note_missing(
                    host,
                    "NSMeasurement -initWithDoubleValue:unit: (unknown unit)",
                    "unit argument is not a modelled NSUnit, so no measurement is created",
                    call_site,
                );
                return Some(Reply::Nil);
            };
            let stored = with_state(|state| {
                if state.measurements.len() >= MAX_OBJECTS {
                    return false;
                }
                state.measurements.insert(
                    receiver,
                    Measurement {
                        value,
                        unit: object,
                    },
                );
                true
            });
            if !stored {
                note_missing(
                    host,
                    "NSMeasurement tracking table full",
                    "measurement table reached its cap; the measurement is not tracked",
                    call_site,
                );
                return Some(Reply::Nil);
            }
            let _ = unit;
            Some(Reply::Object(receiver))
        }
        "doubleValue" => {
            let value = with_state(|state| state.measurements.get(&receiver).map(|m| m.value));
            Some(match value {
                Some(value) => Reply::Double(value),
                None => Reply::Double(0.0),
            })
        }
        "unit" => {
            let unit = with_state(|state| state.measurements.get(&receiver).map(|m| m.unit));
            Some(match unit {
                Some(unit) => Reply::Object(unit),
                None => Reply::Nil,
            })
        }
        "canBeConvertedToUnit:" => {
            let Some(measurement) = with_state(|state| state.measurements.get(&receiver).copied())
            else {
                return Some(Reply::Bool(false));
            };
            let Some(from) = with_state(|state| unit_for(state, measurement.unit)) else {
                return Some(Reply::Bool(false));
            };
            let Some(to) = with_state(|state| unit_for(state, object)) else {
                note_missing(
                    host,
                    "NSMeasurement -canBeConvertedToUnit: (unknown unit)",
                    "argument is not a modelled NSUnit; answered NO",
                    call_site,
                );
                return Some(Reply::Bool(false));
            };
            Some(Reply::Bool(from.dimension == to.dimension))
        }
        // -measurementByConvertingToUnit: allocates a new measurement. Apple
        // raises invalidArgumentException for another dimension; this layer
        // cannot raise, so it answers nil and records the gap.
        "measurementByConvertingToUnit:" => {
            let Some(measurement) = with_state(|state| state.measurements.get(&receiver).copied())
            else {
                return Some(Reply::Nil);
            };
            let Some(from) = with_state(|state| unit_for(state, measurement.unit)) else {
                return Some(Reply::Nil);
            };
            let Some(to) = with_state(|state| unit_for(state, object)) else {
                note_missing(
                    host,
                    "NSMeasurement -measurementByConvertingToUnit: (unknown unit)",
                    "argument is not a modelled NSUnit, so no conversion is possible",
                    call_site,
                );
                return Some(Reply::Nil);
            };
            if from.dimension != to.dimension {
                note_missing(
                    host,
                    "NSMeasurement -measurementByConvertingToUnit: (cross dimension)",
                    "Apple raises invalidArgumentException across dimensions; this layer answers nil",
                    call_site,
                );
                return Some(Reply::Nil);
            }
            let Some(converted) = convert(measurement.value, &from, &to) else {
                note_missing(
                    host,
                    "NSMeasurement -measurementByConvertingToUnit: (zero coefficient)",
                    "target unit has a zero conversion coefficient; no value is defined",
                    call_site,
                );
                return Some(Reply::Nil);
            };
            let handle = host.allocate_object(CLASS_MEASUREMENT);
            if handle == 0 {
                return Some(Reply::Nil);
            }
            let stored = with_state(|state| {
                if state.measurements.len() >= MAX_OBJECTS {
                    return false;
                }
                state.measurements.insert(
                    handle,
                    Measurement {
                        value: converted,
                        unit: object,
                    },
                );
                true
            });
            if !stored {
                note_missing(
                    host,
                    "NSMeasurement tracking table full",
                    "measurement table reached its cap; the conversion result is not tracked",
                    call_site,
                );
                return Some(Reply::Nil);
            }
            Some(Reply::Object(handle))
        }
        "isEqual:" => {
            let mine = with_state(|state| state.measurements.get(&receiver).copied());
            let theirs = with_state(|state| state.measurements.get(&object).copied());
            let (Some(mine), Some(theirs)) = (mine, theirs) else {
                return Some(Reply::Bool(false));
            };
            let same = mine.value == theirs.value
                && match (
                    with_state(|state| unit_for(state, mine.unit)),
                    with_state(|state| unit_for(state, theirs.unit)),
                ) {
                    (Some(a), Some(b)) => same_unit(&a, &b),
                    _ => mine.unit == theirs.unit,
                };
            Some(Reply::Bool(same))
        }
        // The ObjC contract only requires equal objects to share a hash, so a
        // value/unit mix is enough; this is not claimed to be Apple's hash.
        "hash" => {
            let hash = with_state(|state| {
                state
                    .measurements
                    .get(&receiver)
                    .map(|m| m.value.to_bits() ^ u64::from(m.unit))
            });
            Some(Reply::Unsigned(hash.unwrap_or(0)))
        }
        _ => {
            note_missing(
                host,
                &format!("{CLASS_MEASUREMENT} -{selector}"),
                "not modelled by this layer",
                call_site,
            );
            Some(Reply::Nil)
        }
    }
}

fn converter_message(
    host: &mut impl Host,
    receiver: u64,
    selector: &str,
    value: f64,
    value2: f64,
    object: u64,
    call_site: u64,
) -> Option<Reply> {
    let _ = object;
    match selector {
        "initWithCoefficient:" => {
            store_converter(receiver, value, 0.0);
            Some(Reply::Object(receiver))
        }
        "initWithCoefficient:constant:" => {
            store_converter(receiver, value, value2);
            Some(Reply::Object(receiver))
        }
        "coefficient" => Some(Reply::Double(with_state(|state| {
            state
                .converters
                .get(&receiver)
                .map_or(1.0, |c| c.coefficient)
        }))),
        "constant" => Some(Reply::Double(with_state(|state| {
            state.converters.get(&receiver).map_or(0.0, |c| c.constant)
        }))),
        // y = m·x + b
        "baseUnitValueFromValue:" => {
            let converter = with_state(|state| state.converters.get(&receiver).copied());
            Some(match converter {
                Some(c) => Reply::Double(c.coefficient * value + c.constant),
                None => Reply::Double(value),
            })
        }
        // x = (y - b) / m
        "valueFromBaseUnitValue:" => {
            let converter = with_state(|state| state.converters.get(&receiver).copied());
            Some(match converter {
                Some(c) if c.coefficient != 0.0 => {
                    Reply::Double((value - c.constant) / c.coefficient)
                }
                Some(_) => {
                    note_missing(
                        host,
                        "NSUnitConverterLinear -valueFromBaseUnitValue: (zero coefficient)",
                        "inverse conversion is undefined for a zero coefficient",
                        call_site,
                    );
                    Reply::Double(f64::NAN)
                }
                None => Reply::Double(value),
            })
        }
        _ => {
            note_missing(
                host,
                &format!("{CLASS_CONVERTER_LINEAR} -{selector}"),
                "not modelled by this layer",
                call_site,
            );
            Some(Reply::Nil)
        }
    }
}

fn store_converter(receiver: u64, coefficient: f64, constant: f64) {
    with_state(|state| {
        if state.converters.len() >= MAX_OBJECTS {
            return;
        }
        state.converters.insert(
            receiver,
            Converter {
                coefficient,
                constant,
            },
        );
    });
}

fn dimension_message(
    host: &mut impl Host,
    receiver: u64,
    selector: &str,
    object: u64,
    call_site: u64,
) -> Option<Reply> {
    match selector {
        // -converter answers the NSUnitConverterLinear describing this unit in
        // terms of its dimension's base unit.
        "converter" => {
            let Some(unit) = with_state(|state| unit_for(state, receiver)) else {
                return Some(Reply::Nil);
            };
            let handle = host.allocate_object(CLASS_CONVERTER_LINEAR);
            if handle == 0 {
                return Some(Reply::Nil);
            }
            store_converter(handle, unit.coefficient, unit.constant);
            Some(Reply::Object(handle))
        }
        "isEqual:" => {
            let mine = with_state(|state| unit_for(state, receiver));
            let theirs = with_state(|state| unit_for(state, object));
            Some(Reply::Bool(match (mine, theirs) {
                (Some(a), Some(b)) => same_unit(&a, &b),
                _ => false,
            }))
        }
        "hash" => {
            let hash = with_state(|state| {
                state.units.get(&receiver).map(|unit| {
                    // Depends only on dimension and converter, matching
                    // `isEqual:` above, so equal units hash equal.
                    unit.dimension.bytes().fold(0u64, |acc, byte| {
                        acc.wrapping_mul(31).wrapping_add(u64::from(byte))
                    }) ^ unit.coefficient.to_bits()
                        ^ unit.constant.to_bits()
                })
            });
            Some(Reply::Unsigned(hash.unwrap_or(0)))
        }
        // -symbol answers an NSString this layer cannot allocate.
        "symbol" | "description" => {
            note_missing(
                host,
                &format!("NSUnit -{selector}"),
                "answering a string needs NSString allocation this layer does not have",
                call_site,
            );
            Some(Reply::Nil)
        }
        _ => {
            note_missing(
                host,
                &format!("NSUnit -{selector}"),
                "not modelled by this layer",
                call_site,
            );
            Some(Reply::Nil)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stands in for the framework host: hands out ascending handles in the
    /// 0x1000 range, tracks class names, and keeps the log lines it was given.
    #[derive(Default)]
    struct FakeHost {
        next: u64,
        names: HashMap<u64, String>,
        logs: Vec<String>,
    }

    impl FakeHost {
        fn new() -> Self {
            Self {
                next: 0x1000,
                ..Self::default()
            }
        }

        fn class_of(&self, handle: u64) -> Option<String> {
            self.names.get(&handle).cloned()
        }
    }

    impl Host for FakeHost {
        fn allocate_object(&mut self, class: &str) -> u64 {
            let handle = self.next;
            self.next += 0x10;
            self.names.insert(handle, class.to_string());
            handle
        }

        fn class_name(&self, object: u64) -> Option<String> {
            self.class_of(object)
        }

        fn log_missing(&mut self, line: &str) {
            self.logs.push(line.to_string());
        }
    }

    fn unit_handle(host: &mut FakeHost, class: &str, selector: &str) -> u64 {
        match class_message(host, class, selector, 0.0, 0.0, 0) {
            Some(Reply::Object(handle)) => handle,
            other => panic!("{class} +{selector} answered {other:?}"),
        }
    }

    fn measurement(host: &mut FakeHost, value: f64, unit: u64) -> u64 {
        // The objc layer allocates the receiver before init, as ObjC does.
        let handle = host.allocate_object(CLASS_MEASUREMENT);
        let reply = instance_message(
            host,
            handle,
            "initWithDoubleValue:unit:",
            value,
            0.0,
            unit,
            0,
        );
        assert_eq!(reply, Some(Reply::Object(handle)));
        handle
    }

    fn double(reply: Option<Reply>) -> f64 {
        match reply {
            Some(Reply::Double(value)) => value,
            other => panic!("expected a double, got {other:?}"),
        }
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() <= 1e-9 * a.abs().max(b.abs()).max(1.0)
    }

    #[test]
    fn predefined_units_are_singletons_per_class_and_selector() {
        let mut host = FakeHost::new();
        reset();
        let meters = unit_handle(&mut host, "NSUnitLength", "meters");
        let again = unit_handle(&mut host, "NSUnitLength", "meters");
        let feet = unit_handle(&mut host, "NSUnitLength", "feet");
        assert_eq!(meters, again, "the same class method answers one object");
        assert_ne!(meters, feet);
        assert_eq!(host.class_of(meters).as_deref(), Some("NSUnitLength"));
    }

    #[test]
    fn base_unit_is_the_documented_one_per_dimension() {
        let mut host = FakeHost::new();
        reset();
        for (class, base) in [
            ("NSUnitLength", "meters"),
            ("NSUnitMass", "kilograms"),
            ("NSUnitTemperature", "kelvin"),
            ("NSUnitAngle", "degrees"),
            ("NSUnitDuration", "seconds"),
            ("NSUnitSpeed", "metersPerSecond"),
        ] {
            let via_base = match class_message(&mut host, class, "baseUnit", 0.0, 0.0, 0) {
                Some(Reply::Object(handle)) => handle,
                other => panic!("{class} +baseUnit answered {other:?}"),
            };
            let via_name = unit_handle(&mut host, class, base);
            assert_eq!(via_base, via_name, "{class} base unit is {base}");
        }
    }

    #[test]
    fn length_converts_through_the_documented_coefficients() {
        let mut host = FakeHost::new();
        reset();
        let kilometers = unit_handle(&mut host, "NSUnitLength", "kilometers");
        let meters = unit_handle(&mut host, "NSUnitLength", "meters");
        let feet = unit_handle(&mut host, "NSUnitLength", "feet");
        let miles = unit_handle(&mut host, "NSUnitLength", "miles");

        let km = measurement(&mut host, 1.5, kilometers);
        let as_meters = match instance_message(
            &mut host,
            km,
            "measurementByConvertingToUnit:",
            0.0,
            0.0,
            meters,
            0,
        ) {
            Some(Reply::Object(handle)) => handle,
            other => panic!("conversion answered {other:?}"),
        };
        assert!(close(
            double(instance_message(
                &mut host,
                as_meters,
                "doubleValue",
                0.0,
                0.0,
                0,
                0
            )),
            1500.0
        ));

        // 1 mile = 1609.34 m by Apple's table, 1 foot = 0.3048 m.
        let mile = measurement(&mut host, 1.0, miles);
        let mile_feet = match instance_message(
            &mut host,
            mile,
            "measurementByConvertingToUnit:",
            0.0,
            0.0,
            feet,
            0,
        ) {
            Some(Reply::Object(handle)) => handle,
            other => panic!("conversion answered {other:?}"),
        };
        assert!(close(
            double(instance_message(
                &mut host,
                mile_feet,
                "doubleValue",
                0.0,
                0.0,
                0,
                0
            )),
            1609.34 / 0.3048
        ));
    }

    #[test]
    fn mass_and_temperature_conversions_match_the_published_tables() {
        let mut host = FakeHost::new();
        reset();
        let pounds = unit_handle(&mut host, "NSUnitMass", "pounds");
        let kilograms = unit_handle(&mut host, "NSUnitMass", "kilograms");
        let pound = measurement(&mut host, 1.0, pounds);
        let kg = match instance_message(
            &mut host,
            pound,
            "measurementByConvertingToUnit:",
            0.0,
            0.0,
            kilograms,
            0,
        ) {
            Some(Reply::Object(handle)) => handle,
            other => panic!("conversion answered {other:?}"),
        };
        assert!(close(
            double(instance_message(
                &mut host,
                kg,
                "doubleValue",
                0.0,
                0.0,
                0,
                0
            )),
            0.453592
        ));

        // 100 °C is 212 °F; the constant term is what makes this non-trivial.
        let celsius = unit_handle(&mut host, "NSUnitTemperature", "celsius");
        let fahrenheit = unit_handle(&mut host, "NSUnitTemperature", "fahrenheit");
        let boiling = measurement(&mut host, 100.0, celsius);
        let as_f = match instance_message(
            &mut host,
            boiling,
            "measurementByConvertingToUnit:",
            0.0,
            0.0,
            fahrenheit,
            0,
        ) {
            Some(Reply::Object(handle)) => handle,
            other => panic!("conversion answered {other:?}"),
        };
        let value = double(instance_message(
            &mut host,
            as_f,
            "doubleValue",
            0.0,
            0.0,
            0,
            0,
        ));
        assert!(
            (value - 212.0).abs() < 1e-9,
            "100 C converts to 212 F, got {value}"
        );
        // And back, to prove the inverse uses (y - b) / m.
        let back = match instance_message(
            &mut host,
            as_f,
            "measurementByConvertingToUnit:",
            0.0,
            0.0,
            celsius,
            0,
        ) {
            Some(Reply::Object(handle)) => handle,
            other => panic!("conversion answered {other:?}"),
        };
        let celsius_again = double(instance_message(
            &mut host,
            back,
            "doubleValue",
            0.0,
            0.0,
            0,
            0,
        ));
        assert!(
            (celsius_again - 100.0).abs() < 1e-9,
            "round trip returns 100 C, got {celsius_again}"
        );
    }

    #[test]
    fn angle_duration_and_speed_conversions_are_exact_enough_to_assert() {
        let mut host = FakeHost::new();
        reset();
        let convert = |host: &mut FakeHost, value: f64, from: u64, to: u64| -> f64 {
            let measurement = measurement(host, value, from);
            let converted = match instance_message(
                host,
                measurement,
                "measurementByConvertingToUnit:",
                0.0,
                0.0,
                to,
                0,
            ) {
                Some(Reply::Object(handle)) => handle,
                other => panic!("conversion answered {other:?}"),
            };
            double(instance_message(
                host,
                converted,
                "doubleValue",
                0.0,
                0.0,
                0,
                0,
            ))
        };

        let hours = unit_handle(&mut host, "NSUnitDuration", "hours");
        let seconds = unit_handle(&mut host, "NSUnitDuration", "seconds");
        assert_eq!(convert(&mut host, 2.0, hours, seconds), 7200.0);

        let radians = unit_handle(&mut host, "NSUnitAngle", "radians");
        let degrees = unit_handle(&mut host, "NSUnitAngle", "degrees");
        assert!(close(convert(&mut host, 1.0, radians, degrees), 57.2958));

        let kmh = unit_handle(&mut host, "NSUnitSpeed", "kilometersPerHour");
        let ms = unit_handle(&mut host, "NSUnitSpeed", "metersPerSecond");
        assert!(close(convert(&mut host, 100.0, kmh, ms), 27.7778));
    }

    #[test]
    fn cross_dimension_conversion_is_refused_and_recorded() {
        let mut host = FakeHost::new();
        reset();
        let meters = unit_handle(&mut host, "NSUnitLength", "meters");
        let kilograms = unit_handle(&mut host, "NSUnitMass", "kilograms");
        let measurement = measurement(&mut host, 3.0, meters);
        assert_eq!(
            instance_message(
                &mut host,
                measurement,
                "canBeConvertedToUnit:",
                0.0,
                0.0,
                kilograms,
                0
            ),
            Some(Reply::Bool(false))
        );
        assert_eq!(
            instance_message(
                &mut host,
                measurement,
                "measurementByConvertingToUnit:",
                0.0,
                0.0,
                kilograms,
                0xfeed,
            ),
            Some(Reply::Nil)
        );
        assert!(
            host.logs
                .iter()
                .any(|line| line.contains("cross dimension") && line.contains("first_site=0xfeed")),
            "the refusal is recorded with its call site: {:?}",
            host.logs
        );
    }

    #[test]
    fn same_dimension_conversion_is_allowed() {
        let mut host = FakeHost::new();
        reset();
        let meters = unit_handle(&mut host, "NSUnitLength", "meters");
        let feet = unit_handle(&mut host, "NSUnitLength", "feet");
        let measurement = measurement(&mut host, 1.0, meters);
        assert_eq!(
            instance_message(
                &mut host,
                measurement,
                "canBeConvertedToUnit:",
                0.0,
                0.0,
                feet,
                0
            ),
            Some(Reply::Bool(true))
        );
    }

    #[test]
    fn double_value_and_unit_round_trip_through_init() {
        let mut host = FakeHost::new();
        reset();
        let inches = unit_handle(&mut host, "NSUnitLength", "inches");
        let measurement = measurement(&mut host, 12.5, inches);
        assert_eq!(
            instance_message(&mut host, measurement, "doubleValue", 0.0, 0.0, 0, 0),
            Some(Reply::Double(12.5))
        );
        assert_eq!(
            instance_message(&mut host, measurement, "unit", 0.0, 0.0, 0, 0),
            Some(Reply::Object(inches))
        );
    }

    #[test]
    fn init_with_an_unknown_unit_answers_nil_and_records_the_gap() {
        let mut host = FakeHost::new();
        reset();
        let bogus = host.allocate_object("NSObject");
        let reply = instance_message(
            &mut host,
            bogus,
            "initWithDoubleValue:unit:",
            1.0,
            0.0,
            bogus,
            7,
        );
        // bogus is not an NSMeasurement, so this module does not answer at all.
        assert_eq!(reply, None);

        let measurement = host.allocate_object(CLASS_MEASUREMENT);
        let reply = instance_message(
            &mut host,
            measurement,
            "initWithDoubleValue:unit:",
            1.0,
            0.0,
            bogus,
            7,
        );
        assert_eq!(reply, Some(Reply::Nil));
        assert!(host.logs.iter().any(|line| line.contains("unknown unit")));
    }

    #[test]
    fn measurement_equality_compares_value_and_unit() {
        let mut host = FakeHost::new();
        reset();
        let feet = unit_handle(&mut host, "NSUnitLength", "feet");
        let meters = unit_handle(&mut host, "NSUnitLength", "meters");
        let a = measurement(&mut host, 5.0, feet);
        let b = measurement(&mut host, 5.0, feet);
        let c = measurement(&mut host, 5.0, meters);
        let d = measurement(&mut host, 6.0, feet);
        assert_eq!(
            instance_message(&mut host, a, "isEqual:", 0.0, 0.0, b, 0),
            Some(Reply::Bool(true))
        );
        assert_eq!(
            instance_message(&mut host, a, "isEqual:", 0.0, 0.0, c, 0),
            Some(Reply::Bool(false))
        );
        assert_eq!(
            instance_message(&mut host, a, "isEqual:", 0.0, 0.0, d, 0),
            Some(Reply::Bool(false))
        );
        // Equal measurements hash equal, which is the only hash guarantee.
        assert_eq!(
            instance_message(&mut host, a, "hash", 0.0, 0.0, 0, 0),
            instance_message(&mut host, b, "hash", 0.0, 0.0, 0, 0)
        );
    }

    #[test]
    fn unit_equality_and_hash_agree() {
        let mut host = FakeHost::new();
        reset();
        let meters = unit_handle(&mut host, "NSUnitLength", "meters");
        let meters_again = unit_handle(&mut host, "NSUnitLength", "meters");
        let feet = unit_handle(&mut host, "NSUnitLength", "feet");
        assert_eq!(
            instance_message(&mut host, meters, "isEqual:", 0.0, 0.0, meters_again, 0),
            Some(Reply::Bool(true))
        );
        assert_eq!(
            instance_message(&mut host, meters, "isEqual:", 0.0, 0.0, feet, 0),
            Some(Reply::Bool(false))
        );
        assert_eq!(
            instance_message(&mut host, meters, "hash", 0.0, 0.0, 0, 0),
            instance_message(&mut host, meters_again, "hash", 0.0, 0.0, 0, 0)
        );
    }

    #[test]
    fn linear_converter_applies_the_documented_equation() {
        let mut host = FakeHost::new();
        reset();
        // The fahrenheit converter Apple documents: K = 0.5555…·°F + 255.372…
        let converter = host.allocate_object(CLASS_CONVERTER_LINEAR);
        let reply = instance_message(
            &mut host,
            converter,
            "initWithCoefficient:constant:",
            0.55555555555556,
            255.37222222222427,
            0,
            0,
        );
        assert_eq!(reply, Some(Reply::Object(converter)));
        let kelvin = double(instance_message(
            &mut host,
            converter,
            "baseUnitValueFromValue:",
            32.0,
            0.0,
            0,
            0,
        ));
        assert!(
            (kelvin - 273.15).abs() < 1e-9,
            "32 F is 273.15 K, got {kelvin}"
        );
        let fahrenheit = double(instance_message(
            &mut host,
            converter,
            "valueFromBaseUnitValue:",
            373.15,
            0.0,
            0,
            0,
        ));
        assert!(
            (fahrenheit - 212.0).abs() < 1e-9,
            "373.15 K is 212 F, got {fahrenheit}"
        );
        assert!(close(
            double(instance_message(
                &mut host,
                converter,
                "coefficient",
                0.0,
                0.0,
                0,
                0
            )),
            0.55555555555556
        ));
        assert!(close(
            double(instance_message(
                &mut host, converter, "constant", 0.0, 0.0, 0, 0
            )),
            255.37222222222427
        ));
    }

    #[test]
    fn a_unit_answers_its_own_linear_converter() {
        let mut host = FakeHost::new();
        reset();
        let kilometers = unit_handle(&mut host, "NSUnitLength", "kilometers");
        let converter = match instance_message(&mut host, kilometers, "converter", 0.0, 0.0, 0, 0) {
            Some(Reply::Object(handle)) => handle,
            other => panic!("converter answered {other:?}"),
        };
        assert_eq!(
            host.class_of(converter).as_deref(),
            Some(CLASS_CONVERTER_LINEAR)
        );
        assert!(close(
            double(instance_message(
                &mut host,
                converter,
                "coefficient",
                0.0,
                0.0,
                0,
                0
            )),
            1000.0
        ));
        assert_eq!(
            double(instance_message(
                &mut host, converter, "constant", 0.0, 0.0, 0, 0
            )),
            0.0
        );
    }

    #[test]
    fn zero_coefficient_inverse_conversion_is_refused_and_recorded() {
        let mut host = FakeHost::new();
        reset();
        let converter = host.allocate_object(CLASS_CONVERTER_LINEAR);
        instance_message(&mut host, converter, "initWithCoefficient:", 0.0, 0.0, 0, 0);
        let reply = instance_message(
            &mut host,
            converter,
            "valueFromBaseUnitValue:",
            1.0,
            0.0,
            0,
            0xabc,
        );
        match reply {
            Some(Reply::Double(value)) => {
                assert!(value.is_nan(), "no value is defined, got {value}")
            }
            other => panic!("expected a NaN double, got {other:?}"),
        }
        assert!(host
            .logs
            .iter()
            .any(|line| line.contains("zero coefficient") && line.contains("0xabc")));
    }

    #[test]
    fn unsupported_selectors_are_ranked_and_reported_once() {
        let mut host = FakeHost::new();
        reset();
        let meters = unit_handle(&mut host, "NSUnitLength", "meters");
        let measurement = measurement(&mut host, 1.0, meters);
        // Two different unknown selectors, one hit twice.
        for _ in 0..2 {
            instance_message(
                &mut host,
                measurement,
                "measurementByAddingMeasurement:",
                0.0,
                0.0,
                0,
                0x40,
            );
        }
        instance_message(
            &mut host,
            measurement,
            "descriptionWithLocale:",
            0.0,
            0.0,
            0,
            0x44,
        );
        let lines = missing_lines();
        assert_eq!(lines.len(), 2, "one line per distinct selector: {lines:?}");
        assert!(lines.iter().any(
            |line| line.contains("measurementByAddingMeasurement") && line.contains("calls=1")
        ));
        assert!(lines
            .iter()
            .all(|line| line.starts_with("[wineglass:nsmeasurement] missing API #")));
        assert_eq!(host.logs.len(), 2, "each new gap is emitted exactly once");
    }

    #[test]
    fn unknown_classes_are_not_answered() {
        let mut host = FakeHost::new();
        reset();
        let object = host.allocate_object("NSString");
        assert_eq!(
            instance_message(&mut host, object, "doubleValue", 0.0, 0.0, 0, 0),
            None
        );
        assert_eq!(
            class_message(&mut host, "NSString", "string", 0.0, 0.0, 0),
            None
        );
    }

    #[test]
    fn unmodelled_unit_on_a_modelled_class_is_recorded() {
        let mut host = FakeHost::new();
        reset();
        assert_eq!(
            class_message(&mut host, "NSUnitLength", "smoots", 0.0, 0.0, 0x99),
            Some(Reply::Nil)
        );
        assert!(host
            .logs
            .iter()
            .any(|line| line.contains("NSUnitLength smoots") && line.contains("0x99")));
    }
}
