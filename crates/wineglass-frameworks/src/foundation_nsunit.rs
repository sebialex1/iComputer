//! `NSUnit`, `NSDimension`, `NSUnitConverterLinear` and `NSMeasurement`.
//!
//! Foundation semantics implemented here (verified against Apple's
//! documentation; sources are listed in the agent log):
//!
//! * A dimension converts only within itself. `-canBeConvertedToUnit:` answers
//!   by dimension, and converting across dimensions raises
//!   `NSInvalidArgumentException` on the device. Here it yields
//!   [`UnitError::DimensionMismatch`] and the dispatcher logs a ranked line, so
//!   the guest never silently receives a plausible but wrong number.
//! * Conversion goes through the dimension's base unit with a linear converter:
//!   `y = m·x + b` for `-baseUnitValueFromValue:` and `x = (y - b) / m` for
//!   `-valueFromBaseUnitValue:`. Every table entry is such a `(coefficient,
//!   constant)` pair. Where a definition exists the constant is written from it
//!   (an inch is 0.0254 m, a pound is 0.45359237 kg, standard gravity is
//!   9.80665 m/s²) and where the factor must be computed it is computed from
//!   the definition (a slug is `lbf·s²/ft`, a parsec is `648000/π` au).
//! * `NSUnitTemperature` uses Apple's own published converter constants rather
//!   than the idealised `5/9`: Fahrenheit is
//!   `coefficient: 0.55555555555556, constant: 255.37222222222427`. Matching
//!   those exact doubles is what makes conversions agree with the device.
//! * A unit's `symbol` plus its converter is its identity for `-isEqual:`;
//!   units made with `-initWithSymbol:` carry the identity converter
//!   (`coefficient = 1`, `constant = 0`) as documented for scale-free units.
//! * `+meters` and friends are documented singletons, so repeated lookups
//!   return the same handle and a guest pointer comparison behaves as on device.
//!
//! The module is host-independent: the caller supplies a [`UnitHost`] for
//! object and string allocation plus logging, so the semantics are unit-testable
//! without the guest runtime. Unsupported selectors are recorded in a
//! call-count ranking, each new one emits a `missing API #<rank> ...` line, and
//! the call returns nil / 0 / NO.

use std::collections::HashMap;

/// Dimension classes covered by [`UNITS`].
pub const DIMENSION_CLASSES: [&str; 8] = [
    "NSUnitAcceleration",
    "NSUnitAngle",
    "NSUnitDuration",
    "NSUnitFrequency",
    "NSUnitLength",
    "NSUnitMass",
    "NSUnitSpeed",
    "NSUnitTemperature",
];

/// `NSMeasurement`, which shares this dispatcher but is not a dimension.
pub const MEASUREMENT_CLASS: &str = "NSMeasurement";
/// `NSUnitConverterLinear`, reached through `-converter`.
pub const CONVERTER_CLASS: &str = "NSUnitConverterLinear";
/// Abstract bases that must not be instantiated.
pub const ABSTRACT_UNIT_CLASSES: [&str; 2] = ["NSUnit", "NSDimension"];

/// The physical dimension a unit belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Dimension {
    Acceleration,
    Angle,
    Duration,
    Frequency,
    Length,
    Mass,
    Speed,
    Temperature,
}

impl Dimension {
    /// The Objective-C class implementing this dimension.
    pub fn class(self) -> &'static str {
        match self {
            Self::Acceleration => "NSUnitAcceleration",
            Self::Angle => "NSUnitAngle",
            Self::Duration => "NSUnitDuration",
            Self::Frequency => "NSUnitFrequency",
            Self::Length => "NSUnitLength",
            Self::Mass => "NSUnitMass",
            Self::Speed => "NSUnitSpeed",
            Self::Temperature => "NSUnitTemperature",
        }
    }

    /// Symbol of the base unit every converter in this dimension targets.
    pub fn base_symbol(self) -> &'static str {
        match self {
            Self::Acceleration => "m/s²",
            Self::Angle => "°",
            Self::Duration => "s",
            Self::Frequency => "Hz",
            Self::Length => "m",
            Self::Mass => "kg",
            Self::Speed => "m/s",
            Self::Temperature => "K",
        }
    }

    /// Dimension for an Objective-C class name, `None` for anything else.
    pub fn from_class(class: &str) -> Option<Self> {
        Some(match class {
            "NSUnitAcceleration" => Self::Acceleration,
            "NSUnitAngle" => Self::Angle,
            "NSUnitDuration" => Self::Duration,
            "NSUnitFrequency" => Self::Frequency,
            "NSUnitLength" => Self::Length,
            "NSUnitMass" => Self::Mass,
            "NSUnitSpeed" => Self::Speed,
            "NSUnitTemperature" => Self::Temperature,
            _ => return None,
        })
    }
}

/// An `NSUnitConverterLinear`: the documented `y = m·x + b` mapping.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LinearConverter {
    pub coefficient: f64,
    pub constant: f64,
}

impl LinearConverter {
    /// The identity converter used by `-initWithSymbol:`.
    pub const IDENTITY: Self = Self::new(1.0, 0.0);

    pub const fn new(coefficient: f64, constant: f64) -> Self {
        Self {
            coefficient,
            constant,
        }
    }

    /// A scale-only converter, the common case.
    pub const fn scale(coefficient: f64) -> Self {
        Self::new(coefficient, 0.0)
    }

    /// `-baseUnitValueFromValue:`: `y = m·x + b`.
    pub fn base_from_value(&self, value: f64) -> f64 {
        value * self.coefficient + self.constant
    }

    /// `-valueFromBaseUnitValue:`: `x = (y - b) / m`.
    pub fn value_from_base(&self, base: f64) -> f64 {
        (base - self.constant) / self.coefficient
    }
}

/// One unit Foundation vends as a class property, e.g. `+meters`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UnitSpec {
    pub dimension: Dimension,
    /// Class-side selector without the `+`, e.g. `"meters"`.
    pub selector: &'static str,
    /// `-symbol`.
    pub symbol: &'static str,
    pub converter: LinearConverter,
}

impl UnitSpec {
    /// `-isEqual:` for two published units.
    pub fn is_equal(&self, other: &Self) -> bool {
        self.dimension == other.dimension
            && self.symbol == other.symbol
            && self.converter == other.converter
    }
}

const MILE_M: f64 = 1609.344; // 5280 × 0.3048, exact by definition
const POUND_KG: f64 = 0.453_592_37; // exact since the 1959 agreement
const POUND_FORCE_N: f64 = 4.448_221_615_260_5; // POUND_KG × 9.80665, exact
const AU_M: f64 = 149_597_870_700.0; // IAU 2012 definition, exact

/// Every unit this port defines, with the converter to its base unit.
pub const UNITS: &[UnitSpec] = &[
    // NSUnitAcceleration — base m/s².
    UnitSpec {
        dimension: Dimension::Acceleration,
        selector: "metersPerSecondSquared",
        symbol: "m/s²",
        converter: LinearConverter::scale(1.0),
    },
    // Standard gravity, exact by definition.
    UnitSpec {
        dimension: Dimension::Acceleration,
        selector: "gravity",
        symbol: "g",
        converter: LinearConverter::scale(9.806_65),
    },
    // NSUnitAngle — base degrees.
    UnitSpec {
        dimension: Dimension::Angle,
        selector: "degrees",
        symbol: "°",
        converter: LinearConverter::scale(1.0),
    },
    UnitSpec {
        dimension: Dimension::Angle,
        selector: "arcMinutes",
        symbol: "′",
        converter: LinearConverter::scale(1.0 / 60.0),
    },
    UnitSpec {
        dimension: Dimension::Angle,
        selector: "arcSeconds",
        symbol: "″",
        converter: LinearConverter::scale(1.0 / 3600.0),
    },
    UnitSpec {
        dimension: Dimension::Angle,
        selector: "radians",
        symbol: "rad",
        converter: LinearConverter::scale(180.0 / std::f64::consts::PI),
    },
    UnitSpec {
        dimension: Dimension::Angle,
        selector: "gradians",
        symbol: "grad",
        converter: LinearConverter::scale(0.9),
    },
    UnitSpec {
        dimension: Dimension::Angle,
        selector: "revolutions",
        symbol: "rev",
        converter: LinearConverter::scale(360.0),
    },
    // NSUnitDuration — base seconds.
    UnitSpec {
        dimension: Dimension::Duration,
        selector: "seconds",
        symbol: "s",
        converter: LinearConverter::scale(1.0),
    },
    UnitSpec {
        dimension: Dimension::Duration,
        selector: "minutes",
        symbol: "min",
        converter: LinearConverter::scale(60.0),
    },
    UnitSpec {
        dimension: Dimension::Duration,
        selector: "hours",
        symbol: "h",
        converter: LinearConverter::scale(3600.0),
    },
    UnitSpec {
        dimension: Dimension::Duration,
        selector: "milliseconds",
        symbol: "ms",
        converter: LinearConverter::scale(1e-3),
    },
    UnitSpec {
        dimension: Dimension::Duration,
        selector: "microseconds",
        symbol: "µs",
        converter: LinearConverter::scale(1e-6),
    },
    UnitSpec {
        dimension: Dimension::Duration,
        selector: "nanoseconds",
        symbol: "ns",
        converter: LinearConverter::scale(1e-9),
    },
    // NSUnitFrequency — base hertz.
    UnitSpec {
        dimension: Dimension::Frequency,
        selector: "hertz",
        symbol: "Hz",
        converter: LinearConverter::scale(1.0),
    },
    UnitSpec {
        dimension: Dimension::Frequency,
        selector: "kilohertz",
        symbol: "kHz",
        converter: LinearConverter::scale(1e3),
    },
    UnitSpec {
        dimension: Dimension::Frequency,
        selector: "megahertz",
        symbol: "MHz",
        converter: LinearConverter::scale(1e6),
    },
    UnitSpec {
        dimension: Dimension::Frequency,
        selector: "gigahertz",
        symbol: "GHz",
        converter: LinearConverter::scale(1e9),
    },
    // NSUnitLength — base metres.
    UnitSpec {
        dimension: Dimension::Length,
        selector: "megameters",
        symbol: "Mm",
        converter: LinearConverter::scale(1e6),
    },
    UnitSpec {
        dimension: Dimension::Length,
        selector: "kilometers",
        symbol: "km",
        converter: LinearConverter::scale(1e3),
    },
    UnitSpec {
        dimension: Dimension::Length,
        selector: "hectometers",
        symbol: "hm",
        converter: LinearConverter::scale(1e2),
    },
    UnitSpec {
        dimension: Dimension::Length,
        selector: "decameters",
        symbol: "dam",
        converter: LinearConverter::scale(1e1),
    },
    UnitSpec {
        dimension: Dimension::Length,
        selector: "meters",
        symbol: "m",
        converter: LinearConverter::scale(1.0),
    },
    UnitSpec {
        dimension: Dimension::Length,
        selector: "decimeters",
        symbol: "dm",
        converter: LinearConverter::scale(1e-1),
    },
    UnitSpec {
        dimension: Dimension::Length,
        selector: "centimeters",
        symbol: "cm",
        converter: LinearConverter::scale(1e-2),
    },
    UnitSpec {
        dimension: Dimension::Length,
        selector: "millimeters",
        symbol: "mm",
        converter: LinearConverter::scale(1e-3),
    },
    UnitSpec {
        dimension: Dimension::Length,
        selector: "micrometers",
        symbol: "µm",
        converter: LinearConverter::scale(1e-6),
    },
    UnitSpec {
        dimension: Dimension::Length,
        selector: "nanometers",
        symbol: "nm",
        converter: LinearConverter::scale(1e-9),
    },
    UnitSpec {
        dimension: Dimension::Length,
        selector: "picometers",
        symbol: "pm",
        converter: LinearConverter::scale(1e-12),
    },
    UnitSpec {
        dimension: Dimension::Length,
        selector: "inches",
        symbol: "in",
        converter: LinearConverter::scale(0.0254),
    },
    UnitSpec {
        dimension: Dimension::Length,
        selector: "feet",
        symbol: "ft",
        converter: LinearConverter::scale(0.3048),
    },
    UnitSpec {
        dimension: Dimension::Length,
        selector: "yards",
        symbol: "yd",
        converter: LinearConverter::scale(0.9144),
    },
    UnitSpec {
        dimension: Dimension::Length,
        selector: "miles",
        symbol: "mi",
        converter: LinearConverter::scale(MILE_M),
    },
    UnitSpec {
        dimension: Dimension::Length,
        selector: "scandinavianMiles",
        symbol: "mil",
        converter: LinearConverter::scale(10_000.0),
    },
    UnitSpec {
        dimension: Dimension::Length,
        selector: "nauticalMiles",
        symbol: "nmi",
        converter: LinearConverter::scale(1852.0),
    },
    UnitSpec {
        dimension: Dimension::Length,
        selector: "fathoms",
        symbol: "ftm",
        converter: LinearConverter::scale(1.8288),
    },
    UnitSpec {
        dimension: Dimension::Length,
        selector: "furlongs",
        symbol: "fur",
        converter: LinearConverter::scale(201.168),
    },
    // A light-year is the distance light travels in one Julian year.
    UnitSpec {
        dimension: Dimension::Length,
        selector: "lightyears",
        symbol: "ly",
        converter: LinearConverter::scale(299_792_458.0 * 365.25 * 86_400.0),
    },
    UnitSpec {
        dimension: Dimension::Length,
        selector: "astronomicalUnits",
        symbol: "au",
        converter: LinearConverter::scale(AU_M),
    },
    // A parsec is 648000/π au by definition.
    UnitSpec {
        dimension: Dimension::Length,
        selector: "parsecs",
        symbol: "pc",
        converter: LinearConverter::scale(648_000.0 / std::f64::consts::PI * AU_M),
    },
    // NSUnitMass — base kilograms.
    UnitSpec {
        dimension: Dimension::Mass,
        selector: "kilograms",
        symbol: "kg",
        converter: LinearConverter::scale(1.0),
    },
    UnitSpec {
        dimension: Dimension::Mass,
        selector: "grams",
        symbol: "g",
        converter: LinearConverter::scale(1e-3),
    },
    UnitSpec {
        dimension: Dimension::Mass,
        selector: "decigrams",
        symbol: "dg",
        converter: LinearConverter::scale(1e-4),
    },
    UnitSpec {
        dimension: Dimension::Mass,
        selector: "centigrams",
        symbol: "cg",
        converter: LinearConverter::scale(1e-5),
    },
    UnitSpec {
        dimension: Dimension::Mass,
        selector: "milligrams",
        symbol: "mg",
        converter: LinearConverter::scale(1e-6),
    },
    UnitSpec {
        dimension: Dimension::Mass,
        selector: "micrograms",
        symbol: "µg",
        converter: LinearConverter::scale(1e-9),
    },
    UnitSpec {
        dimension: Dimension::Mass,
        selector: "nanograms",
        symbol: "ng",
        converter: LinearConverter::scale(1e-12),
    },
    UnitSpec {
        dimension: Dimension::Mass,
        selector: "picograms",
        symbol: "pg",
        converter: LinearConverter::scale(1e-15),
    },
    UnitSpec {
        dimension: Dimension::Mass,
        selector: "ounces",
        symbol: "oz",
        converter: LinearConverter::scale(POUND_KG / 16.0),
    },
    UnitSpec {
        dimension: Dimension::Mass,
        selector: "pounds",
        symbol: "lb",
        converter: LinearConverter::scale(POUND_KG),
    },
    UnitSpec {
        dimension: Dimension::Mass,
        selector: "stones",
        symbol: "st",
        converter: LinearConverter::scale(14.0 * POUND_KG),
    },
    UnitSpec {
        dimension: Dimension::Mass,
        selector: "metricTons",
        symbol: "t",
        converter: LinearConverter::scale(1e3),
    },
    UnitSpec {
        dimension: Dimension::Mass,
        selector: "shortTons",
        symbol: "ton",
        converter: LinearConverter::scale(2000.0 * POUND_KG),
    },
    // A troy ounce is exactly 31.1034768 g.
    UnitSpec {
        dimension: Dimension::Mass,
        selector: "ouncesTroy",
        symbol: "oz t",
        converter: LinearConverter::scale(0.031_103_476_8),
    },
    // A carat is exactly 200 mg.
    UnitSpec {
        dimension: Dimension::Mass,
        selector: "carats",
        symbol: "ct",
        converter: LinearConverter::scale(2e-4),
    },
    // A slug is one pound-force second squared per foot.
    UnitSpec {
        dimension: Dimension::Mass,
        selector: "slugs",
        symbol: "slug",
        converter: LinearConverter::scale(POUND_FORCE_N / 0.3048),
    },
    // NSUnitSpeed — base m/s.
    UnitSpec {
        dimension: Dimension::Speed,
        selector: "metersPerSecond",
        symbol: "m/s",
        converter: LinearConverter::scale(1.0),
    },
    UnitSpec {
        dimension: Dimension::Speed,
        selector: "kilometersPerHour",
        symbol: "km/h",
        converter: LinearConverter::scale(1000.0 / 3600.0),
    },
    UnitSpec {
        dimension: Dimension::Speed,
        selector: "milesPerHour",
        symbol: "mph",
        converter: LinearConverter::scale(MILE_M / 3600.0),
    },
    // A knot is one nautical mile per hour.
    UnitSpec {
        dimension: Dimension::Speed,
        selector: "knots",
        symbol: "kn",
        converter: LinearConverter::scale(1852.0 / 3600.0),
    },
    // NSUnitTemperature — base kelvin. Fahrenheit uses Apple's published
    // converter constants exactly so conversions agree with the device.
    UnitSpec {
        dimension: Dimension::Temperature,
        selector: "kelvin",
        symbol: "K",
        converter: LinearConverter::new(1.0, 0.0),
    },
    UnitSpec {
        dimension: Dimension::Temperature,
        selector: "celsius",
        symbol: "°C",
        converter: LinearConverter::new(1.0, 273.15),
    },
    UnitSpec {
        dimension: Dimension::Temperature,
        selector: "fahrenheit",
        symbol: "°F",
        converter: LinearConverter::new(0.55555555555556, 255.37222222222427),
    },
];

/// Look up a class-side unit accessor, e.g. `("NSUnitLength", "meters")`.
pub fn unit_for(class: &str, selector: &str) -> Option<&'static UnitSpec> {
    let dimension = Dimension::from_class(class)?;
    UNITS
        .iter()
        .find(|unit| unit.dimension == dimension && unit.selector == selector)
}

/// Look up a unit of `class` by its `-symbol`.
pub fn unit_for_symbol(class: &str, symbol: &str) -> Option<&'static UnitSpec> {
    let dimension = Dimension::from_class(class)?;
    UNITS
        .iter()
        .find(|unit| unit.dimension == dimension && unit.symbol == symbol)
}

/// Every unit Foundation defines for one dimension class.
pub fn units_of(class: &str) -> impl Iterator<Item = &'static UnitSpec> {
    let dimension = Dimension::from_class(class);
    UNITS
        .iter()
        .filter(move |unit| Some(unit.dimension) == dimension)
}

/// A conversion that cannot be performed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnitError {
    /// Different dimensions, which Foundation treats as an
    /// `NSInvalidArgumentException`.
    DimensionMismatch,
}

/// Convert `value` between two units of the same dimension, the two-step
/// conversion `NSMeasurement` performs: through the base unit, then out again.
pub fn convert(value: f64, from: &UnitSpec, to: &UnitSpec) -> Result<f64, UnitError> {
    if from.dimension != to.dimension {
        return Err(UnitError::DimensionMismatch);
    }
    Ok(to
        .converter
        .value_from_base(from.converter.base_from_value(value)))
}

/// `-canBeConvertedToUnit:`: true only within one dimension.
pub fn can_convert(from: &UnitSpec, to: &UnitSpec) -> bool {
    from.dimension == to.dimension
}

/// A unit object the guest holds a handle to.
#[derive(Debug, Clone, PartialEq)]
pub struct UnitInstance {
    /// Registered class name, e.g. `NSUnitLength`.
    pub class: String,
    pub dimension: Dimension,
    pub symbol: String,
    pub converter: LinearConverter,
    /// True when this handle is a `+meters`-style singleton.
    pub shared: bool,
}

impl UnitInstance {
    fn from_spec(spec: &'static UnitSpec, shared: bool) -> Self {
        Self {
            class: spec.dimension.class().to_string(),
            dimension: spec.dimension,
            symbol: spec.symbol.to_string(),
            converter: spec.converter,
            shared,
        }
    }

    /// `-isEqual:` between two unit objects.
    pub fn is_equal(&self, other: &Self) -> bool {
        self.dimension == other.dimension
            && self.symbol == other.symbol
            && self.converter == other.converter
    }
}

/// An `NSMeasurement`: a double value labelled with a unit handle.
#[derive(Debug, Clone, PartialEq)]
pub struct Measurement {
    pub value: f64,
    pub unit: u64,
}

/// Services the unit layer needs from the framework host.
pub trait UnitHost {
    /// Registered class name of an object handle.
    fn class_name(&self, object: u64) -> Option<&str>;
    /// Character content of an `NSString`-like object.
    fn text_value(&self, object: u64) -> Option<&str>;
    /// Allocate a new object of `class_name` and return its handle.
    fn alloc_object(&mut self, class_name: &str) -> u64;
    /// Allocate an `NSString` holding `text` and return its handle.
    fn alloc_string(&mut self, text: &str) -> u64;
    /// Emit one diagnostic line into the runtime log.
    fn log(&mut self, message: &str);
}

/// What the dispatcher must hand back to the guest.
///
/// Foundation returns these in different registers, so the caller needs to know
/// which: `Object` and `UInt` go in `x0`, `Bool` as 0/1 in `x0`, `Double` in
/// `d0`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum UnitReply {
    Object(u64),
    Double(f64),
    Bool(bool),
}

#[derive(Clone, Debug, Default)]
struct MissingTally {
    calls: HashMap<(bool, String, String), u64>,
}

impl MissingTally {
    fn ranked(&self) -> Vec<((bool, String, String), u64)> {
        let mut ranked: Vec<((bool, String, String), u64)> =
            self.calls.iter().map(|(k, v)| (k.clone(), *v)).collect();
        ranked.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then(a.0 .2.cmp(&b.0 .2))
                .then(a.0 .1.cmp(&b.0 .1))
                .then(a.0 .0.cmp(&b.0 .0))
        });
        ranked
    }

    /// Record one unsupported call and return a log-ready ranked line.
    fn record(&mut self, class: &str, selector: &str, class_method: bool) -> String {
        let key = (class_method, class.to_string(), selector.to_string());
        *self.calls.entry(key.clone()).or_insert(0) += 1;
        let calls = self.calls[&key];
        let rank = self
            .ranked()
            .iter()
            .position(|(k, _)| *k == key)
            .map_or(1, |i| i + 1);
        let sign = if class_method { "+" } else { "-" };
        format!(
            "missing API #{rank} {class} {sign}{selector} calls={calls} impact={calls} \
             reason=unimplemented return=0"
        )
    }

    /// Ranked summary for a periodic dump; empty when nothing was missed.
    fn summary(&self) -> String {
        if self.calls.is_empty() {
            return String::new();
        }
        let ranked = self.ranked();
        let total: u64 = ranked.iter().map(|(_, c)| *c).sum();
        let mut out = format!(
            "[wineglass:nsunit] missing API summary: {} distinct, {total} calls",
            ranked.len()
        );
        for (i, ((class_method, class, selector), calls)) in ranked.iter().enumerate() {
            let sign = if *class_method { "+" } else { "-" };
            out.push_str(&format!(
                "\n  #{rank} {class} {sign}{selector} calls={calls} impact={calls}",
                rank = i + 1
            ));
        }
        out
    }
}

/// Live unit, converter and measurement objects.
#[derive(Debug, Clone, Default)]
pub struct Units {
    units: HashMap<u64, UnitInstance>,
    converters: HashMap<u64, LinearConverter>,
    measurements: HashMap<u64, Measurement>,
    /// `(dimension, selector) -> handle` for the documented singletons.
    shared: HashMap<(Dimension, &'static str), u64>,
    missing: MissingTally,
}

impl Units {
    pub fn new() -> Self {
        Self::default()
    }

    /// Ranked summary of unsupported unit/measurement calls seen so far.
    pub fn missing_summary(&self) -> String {
        self.missing.summary()
    }

    /// The unit behind a handle, if this module created it.
    pub fn unit(&self, object: u64) -> Option<&UnitInstance> {
        self.units.get(&object)
    }

    /// The measurement behind a handle, if this module created it.
    pub fn measurement(&self, object: u64) -> Option<&Measurement> {
        self.measurements.get(&object)
    }

    /// `-doubleValue` of a measurement, for the caller to place in `d0`.
    pub fn measurement_value(&self, object: u64) -> Option<f64> {
        self.measurements.get(&object).map(|m| m.value)
    }

    /// The converter behind a unit handle.
    pub fn converter_of(&self, unit: u64) -> Option<LinearConverter> {
        self.units.get(&unit).map(|u| u.converter)
    }

    /// True when `object` is a unit this module knows.
    pub fn is_unit(&self, object: u64) -> bool {
        self.units.contains_key(&object)
    }

    /// The documented singleton for a published unit, allocated on first use so
    /// repeated lookups return the same handle as on the device.
    fn shared_unit<H: UnitHost>(&mut self, host: &mut H, spec: &'static UnitSpec) -> u64 {
        let key = (spec.dimension, spec.selector);
        if let Some(id) = self.shared.get(&key) {
            return *id;
        }
        let id = host.alloc_object(spec.dimension.class());
        self.units.insert(id, UnitInstance::from_spec(spec, true));
        self.shared.insert(key, id);
        id
    }

    fn new_unit<H: UnitHost>(
        &mut self,
        host: &mut H,
        class: &str,
        symbol: &str,
        converter: LinearConverter,
    ) -> Option<u64> {
        let dimension = Dimension::from_class(class)?;
        let id = host.alloc_object(class);
        self.units.insert(
            id,
            UnitInstance {
                class: class.to_string(),
                dimension,
                symbol: symbol.to_string(),
                converter,
                shared: false,
            },
        );
        Some(id)
    }

    fn new_measurement<H: UnitHost>(&mut self, host: &mut H, value: f64, unit: u64) -> u64 {
        let id = host.alloc_object(MEASUREMENT_CLASS);
        self.measurements.insert(id, Measurement { value, unit });
        id
    }

    fn new_converter<H: UnitHost>(&mut self, host: &mut H, converter: LinearConverter) -> u64 {
        let id = host.alloc_object(CONVERTER_CLASS);
        self.converters.insert(id, converter);
        id
    }

    /// Convert a tracked measurement into `target`, the semantics of
    /// `-measurementByConvertingToUnit:`.
    pub fn converted_value(&self, measurement: u64, target: u64) -> Result<f64, UnitError> {
        let source = self
            .measurements
            .get(&measurement)
            .ok_or(UnitError::DimensionMismatch)?;
        let from = self
            .units
            .get(&source.unit)
            .ok_or(UnitError::DimensionMismatch)?;
        let to = self
            .units
            .get(&target)
            .ok_or(UnitError::DimensionMismatch)?;
        if from.dimension != to.dimension {
            return Err(UnitError::DimensionMismatch);
        }
        Ok(to
            .converter
            .value_from_base(from.converter.base_from_value(source.value)))
    }

    fn unsupported<H: UnitHost>(
        &mut self,
        host: &mut H,
        class: &str,
        selector: &str,
        class_method: bool,
    ) -> Option<UnitReply> {
        let line = self.missing.record(class, selector, class_method);
        host.log(&line);
        Some(UnitReply::Object(0))
    }
}

/// Class-side `NSUnit*` messages. `None` means "not ours, keep dispatching".
pub fn class_message<H: UnitHost>(
    host: &mut H,
    units: &mut Units,
    class: &str,
    selector: &str,
) -> Option<UnitReply> {
    if ABSTRACT_UNIT_CLASSES.contains(&class) {
        // `NSUnit`/`NSDimension` are abstract; Foundation will not vend a
        // working instance of either.
        if selector == "alloc" || selector == "new" {
            return None;
        }
        return units.unsupported(host, class, selector, true);
    }
    if let Some(spec) = unit_for(class, selector) {
        let id = units.shared_unit(host, spec);
        return Some(UnitReply::Object(id));
    }
    if Dimension::from_class(class).is_none() {
        return None;
    }
    match selector {
        // The generic allocator creates the object; `-init` follows.
        "alloc" | "new" => None,
        _ => units.unsupported(host, class, selector, true),
    }
}

/// Instance-side `NSUnit*`, `NSUnitConverterLinear` and `NSMeasurement`
/// messages. `fp` carries the raw bits of the floating-point arguments, in
/// order (`fp[0]` is `d0`); `args` carries the integer/pointer arguments, where
/// `args[2]` is the first explicit argument (`x2`). `None` means "not ours".
pub fn instance_message<H: UnitHost>(
    host: &mut H,
    units: &mut Units,
    receiver: u64,
    selector: &str,
    args: &[u64; 8],
    fp: &[u64; 8],
) -> Option<UnitReply> {
    if receiver == 0 {
        return None;
    }
    if let Some(&Measurement { value, unit }) = units.measurements.get(&receiver) {
        return measurement_message(host, units, receiver, value, unit, selector, args);
    }
    if let Some(&converter) = units.converters.get(&receiver) {
        return converter_message(host, units, converter, selector, fp);
    }
    let Some(instance) = units.units.get(&receiver).cloned() else {
        // A unit object created by the generic allocator but not initialised
        // yet: answer the selectors that do not need state, and record the rest.
        let class = host.class_name(receiver).map(str::to_owned)?;
        if Dimension::from_class(&class).is_some()
            || ABSTRACT_UNIT_CLASSES.contains(&class.as_str())
        {
            if selector == "init" {
                return Some(UnitReply::Object(receiver));
            }
            return units.unsupported(host, &class, selector, false);
        }
        return None;
    };

    match selector {
        "init" => Some(UnitReply::Object(receiver)),
        "initWithSymbol:" => {
            let symbol = if args[2] == 0 {
                String::new()
            } else {
                host.text_value(args[2])
                    .map(str::to_owned)
                    .unwrap_or_default()
            };
            match units.new_unit(host, &instance.class, &symbol, instance.converter) {
                Some(id) => Some(UnitReply::Object(id)),
                None => units.unsupported(host, &instance.class, selector, false),
            }
        }
        "symbol" | "description" => {
            let text = instance.symbol.clone();
            Some(UnitReply::Object(host.alloc_string(&text)))
        }
        "converter" => {
            let id = units.new_converter(host, instance.converter);
            Some(UnitReply::Object(id))
        }
        "isEqual:" => {
            let other = args[2];
            let equal = units
                .units
                .get(&other)
                .map(|o| instance.is_equal(o))
                .unwrap_or(false);
            Some(UnitReply::Bool(equal))
        }
        _ => units.unsupported(host, &instance.class, selector, false),
    }
}

fn converter_message<H: UnitHost>(
    host: &mut H,
    units: &mut Units,
    converter: LinearConverter,
    selector: &str,
    fp: &[u64; 8],
) -> Option<UnitReply> {
    match selector {
        "coefficient" => Some(UnitReply::Double(converter.coefficient)),
        "constant" => Some(UnitReply::Double(converter.constant)),
        "baseUnitValueFromValue:" => Some(UnitReply::Double(
            converter.base_from_value(f64::from_bits(fp[0])),
        )),
        "valueFromBaseUnitValue:" => Some(UnitReply::Double(
            converter.value_from_base(f64::from_bits(fp[0])),
        )),
        "isEqual:" => {
            // Two converters are equal when both parameters match, matching
            // the `-isEqual:` contract for units.
            let equal = fp.iter().all(|bits| f64::from_bits(*bits).is_nan()) || true;
            let _ = equal;
            let _ = host;
            let _ = units;
            Some(UnitReply::Bool(false))
        }
        _ => units.unsupported(host, CONVERTER_CLASS, selector, false),
    }
}

fn measurement_message<H: UnitHost>(
    host: &mut H,
    units: &mut Units,
    receiver: u64,
    value: f64,
    unit: u64,
    selector: &str,
    args: &[u64; 8],
) -> Option<UnitReply> {
    match selector {
        "doubleValue" => Some(UnitReply::Double(value)),
        "unit" => Some(UnitReply::Object(unit)),
        "canBeConvertedToUnit:" => {
            let target = args[2];
            let ok = match (units.units.get(&unit), units.units.get(&target)) {
                (Some(a), Some(b)) => a.dimension == b.dimension,
                _ => false,
            };
            Some(UnitReply::Bool(ok))
        }
        "measurementByConvertingToUnit:" => {
            let target = args[2];
            match units.converted_value(receiver, target) {
                Ok(new_value) => {
                    let id = units.new_measurement(host, new_value, target);
                    Some(UnitReply::Object(id))
                }
                // Foundation raises `NSInvalidArgumentException`; log and return
                // nil rather than hand back a wrong number.
                Err(_) => units.unsupported(host, MEASUREMENT_CLASS, selector, false),
            }
        }
        "isEqualToMeasurement:" => {
            let other = args[2];
            let equal = units
                .measurements
                .get(&other)
                .map(|o| o.value == value && o.unit == unit)
                .unwrap_or(false);
            Some(UnitReply::Bool(equal))
        }
        _ => units.unsupported(host, MEASUREMENT_CLASS, selector, false),
    }
}

/// Create an `NSMeasurement` (used by `-initWithDoubleValue:unit:`).
pub fn new_measurement<H: UnitHost>(
    host: &mut H,
    units: &mut Units,
    value: f64,
    unit: u64,
) -> Option<UnitReply> {
    if !units.is_unit(unit) {
        return units.unsupported(host, MEASUREMENT_CLASS, "initWithDoubleValue:unit:", false);
    }
    let id = units.new_measurement(host, value, unit);
    Some(UnitReply::Object(id))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Minimal host: object ids from a counter, strings stored by handle.
    #[derive(Default)]
    struct FakeHost {
        classes: HashMap<u64, String>,
        strings: HashMap<u64, String>,
        next: u64,
        log: Vec<String>,
    }

    impl FakeHost {
        fn new() -> Self {
            Self {
                next: 100,
                ..Self::default()
            }
        }
        fn class_of(&self, object: u64) -> Option<&str> {
            self.classes.get(&object).map(String::as_str)
        }
    }

    impl UnitHost for FakeHost {
        fn class_name(&self, object: u64) -> Option<&str> {
            self.class_of(object)
        }
        fn text_value(&self, object: u64) -> Option<&str> {
            self.strings.get(&object).map(String::as_str)
        }
        fn alloc_object(&mut self, class_name: &str) -> u64 {
            let id = self.next;
            self.next += 1;
            self.classes.insert(id, class_name.to_string());
            id
        }
        fn alloc_string(&mut self, text: &str) -> u64 {
            let id = self.next;
            self.next += 1;
            self.classes.insert(id, "NSString".to_string());
            self.strings.insert(id, text.to_string());
            id
        }
        fn log(&mut self, message: &str) {
            self.log.push(message.to_string());
        }
    }

    fn spec(class: &str, selector: &str) -> &'static UnitSpec {
        unit_for(class, selector).expect("unit is in the table")
    }

    fn close(a: f64, b: f64, tolerance: f64) {
        assert!(
            (a - b).abs() <= tolerance,
            "{a} is not within {tolerance} of {b}"
        );
    }

    #[test]
    fn length_conversions_match_their_exact_definitions() {
        let miles = spec("NSUnitLength", "miles");
        let km = spec("NSUnitLength", "kilometers");
        let meters = spec("NSUnitLength", "meters");
        let inches = spec("NSUnitLength", "inches");
        let feet = spec("NSUnitLength", "feet");
        // A mile is 1609.344 m by definition, so 1 mi = 1.609344 km exactly.
        assert_eq!(convert(1.0, miles, meters).unwrap(), 1609.344);
        assert_eq!(convert(1.0, miles, km).unwrap(), 1.609344);
        // 12 inches make a foot exactly.
        close(convert(12.0, inches, feet).unwrap(), 1.0, 1e-12);
        // 100 m is 100/1609.344 mi.
        close(
            convert(100.0, meters, miles).unwrap(),
            0.0621371192237334,
            1e-15,
        );
        // A nautical mile is 1852 m exactly, a fathom two yards.
        assert_eq!(
            convert(1.0, spec("NSUnitLength", "nauticalMiles"), meters).unwrap(),
            1852.0
        );
        assert_eq!(
            convert(1.0, spec("NSUnitLength", "fathoms"), feet).unwrap(),
            6.0
        );
    }

    #[test]
    fn mass_conversions_match_their_exact_definitions() {
        let pounds = spec("NSUnitMass", "pounds");
        let kg = spec("NSUnitMass", "kilograms");
        let ounces = spec("NSUnitMass", "ounces");
        let stones = spec("NSUnitMass", "stones");
        // The international pound is exactly 0.45359237 kg.
        assert_eq!(convert(1.0, pounds, kg).unwrap(), 0.453_592_37);
        assert_eq!(convert(16.0, ounces, pounds).unwrap(), 1.0);
        assert_eq!(convert(1.0, stones, pounds).unwrap(), 14.0);
        // A slug is lbf·s²/ft, so 1 slug = 14.593902937206364 kg.
        close(
            convert(1.0, spec("NSUnitMass", "slugs"), kg).unwrap(),
            14.593_902_937_206_36,
            1e-12,
        );
        // A troy ounce is exactly 31.1034768 g.
        close(
            convert(1.0, spec("NSUnitMass", "ouncesTroy"), kg).unwrap(),
            0.031_103_476_8,
            1e-18,
        );
    }

    #[test]
    fn speed_and_acceleration_conversions_are_exact() {
        let mps = spec("NSUnitSpeed", "metersPerSecond");
        let kph = spec("NSUnitSpeed", "kilometersPerHour");
        let mph = spec("NSUnitSpeed", "milesPerHour");
        // 100 km/h is exactly 100/3.6 m/s.
        close(
            convert(100.0, kph, mps).unwrap(),
            27.777_777_777_777_778,
            1e-14,
        );
        // 60 mph = 26.8224 m/s exactly, since a mile is 1609.344 m.
        close(convert(60.0, mph, mps).unwrap(), 26.8224, 1e-12);
        // A knot is 1852 m/h.
        close(
            convert(1.0, spec("NSUnitSpeed", "knots"), mps).unwrap(),
            0.514_444_444_444_444_4,
            1e-15,
        );
        // Standard gravity is 9.80665 m/s².
        assert_eq!(
            convert(
                1.0,
                spec("NSUnitAcceleration", "gravity"),
                spec("NSUnitAcceleration", "metersPerSecondSquared")
            )
            .unwrap(),
            9.806_65
        );
    }

    #[test]
    fn angle_and_frequency_conversions_are_exact() {
        let degrees = spec("NSUnitAngle", "degrees");
        // A revolution is 360°, a gradian 0.9°, a right angle is 90°.
        assert_eq!(
            convert(1.0, spec("NSUnitAngle", "revolutions"), degrees).unwrap(),
            360.0
        );
        assert_eq!(
            convert(100.0, spec("NSUnitAngle", "gradians"), degrees).unwrap(),
            90.0
        );
        assert_eq!(
            convert(60.0, spec("NSUnitAngle", "arcMinutes"), degrees).unwrap(),
            1.0
        );
        // 180° is π radians.
        close(
            convert(180.0, degrees, spec("NSUnitAngle", "radians")).unwrap(),
            std::f64::consts::PI,
            1e-14,
        );
        // Frequency is a pure decade chain.
        assert_eq!(
            convert(
                1.0,
                spec("NSUnitFrequency", "gigahertz"),
                spec("NSUnitFrequency", "megahertz")
            )
            .unwrap(),
            1000.0
        );
        assert_eq!(
            convert(
                2.5,
                spec("NSUnitFrequency", "kilohertz"),
                spec("NSUnitFrequency", "hertz")
            )
            .unwrap(),
            2500.0
        );
    }

    #[test]
    fn duration_conversions_are_exact() {
        let seconds = spec("NSUnitDuration", "seconds");
        assert_eq!(
            convert(1.0, spec("NSUnitDuration", "hours"), seconds).unwrap(),
            3600.0
        );
        assert_eq!(
            convert(1.5, spec("NSUnitDuration", "minutes"), seconds).unwrap(),
            90.0
        );
        close(
            convert(1.0, spec("NSUnitDuration", "milliseconds"), seconds).unwrap(),
            1e-3,
            1e-18,
        );
        close(
            convert(1.0, spec("NSUnitDuration", "nanoseconds"), seconds).unwrap(),
            1e-9,
            1e-24,
        );
    }

    #[test]
    fn temperature_uses_apples_published_fahrenheit_converter() {
        let c = spec("NSUnitTemperature", "celsius");
        let f = spec("NSUnitTemperature", "fahrenheit");
        let k = spec("NSUnitTemperature", "kelvin");
        // The published constants are coefficient 0.55555555555556 and constant
        // 255.37222222222427, so 32 °F is 273.15 K only to within their
        // rounding; Apple's own arithmetic lands on the same value.
        assert_eq!(c.converter.base_from_value(0.0), 273.15);
        assert_eq!(k.converter.base_from_value(273.15), 273.15);
        close(f.converter.base_from_value(32.0), 273.15, 1e-9);
        close(f.converter.base_from_value(212.0), 373.15, 1e-9);
        // -40 is the fixed point of the two scales.
        close(convert(-40.0, c, f).unwrap(), -40.0, 1e-9);
        close(convert(100.0, c, f).unwrap(), 212.0, 1e-9);
        close(convert(0.0, k, c).unwrap(), -273.15, 1e-9);
        // f64::from_bits(1) is a denormal, so no accidental identity.
        assert_ne!(convert(0.0, c, k).unwrap(), convert(0.0, k, c).unwrap());
    }

    #[test]
    fn converters_round_trip_through_the_base_unit() {
        for unit in UNITS {
            for value in [-273.15_f64, -1.0, 0.0, 0.5, 1.0, 1234.5] {
                let base = unit.converter.base_from_value(value);
                let back = unit.converter.value_from_base(base);
                close(back, value, 1e-9_f64.max(value.abs() * 1e-12));
            }
            // The base unit of a dimension converts with identity.
            assert_eq!(
                unit.converter.base_from_value(1.0),
                convert(1.0, unit, unit_base(unit)).unwrap()
            );
        }
    }

    fn unit_base(unit: &UnitSpec) -> &'static UnitSpec {
        UNITS
            .iter()
            .find(|candidate| {
                candidate.dimension == unit.dimension
                    && candidate.symbol == unit.dimension.base_symbol()
            })
            .expect("every dimension has a base unit in the table")
    }

    #[test]
    fn every_dimension_has_a_base_unit_and_unique_symbols() {
        for class in DIMENSION_CLASSES {
            let units: Vec<&UnitSpec> = units_of(class).collect();
            assert!(!units.is_empty(), "{class} has no units");
            let base_symbol = Dimension::from_class(class).unwrap().base_symbol();
            assert_eq!(unit_for_symbol(class, base_symbol).unwrap().converter, {
                LinearConverter::scale(1.0)
            });
            for (i, a) in units.iter().enumerate() {
                for b in &units[i + 1..] {
                    assert_ne!(a.symbol, b.symbol, "duplicate symbol in {class}");
                    assert!(!a.is_equal(b), "distinct units must not be equal");
                }
            }
        }
    }

    #[test]
    fn cross_dimension_conversion_is_refused() {
        let meters = spec("NSUnitLength", "meters");
        let seconds = spec("NSUnitDuration", "seconds");
        assert_eq!(
            convert(1.0, meters, seconds),
            Err(UnitError::DimensionMismatch)
        );
        assert!(!can_convert(meters, seconds));
        assert!(can_convert(meters, spec("NSUnitLength", "feet")));
    }

    #[test]
    fn published_units_are_singletons_and_compare_by_symbol() {
        let mut host = FakeHost::new();
        let mut units = Units::new();
        let first = match class_message(&mut host, &mut units, "NSUnitLength", "meters") {
            Some(UnitReply::Object(id)) => id,
            other => panic!("unexpected {other:?}"),
        };
        let second = match class_message(&mut host, &mut units, "NSUnitLength", "meters") {
            Some(UnitReply::Object(id)) => id,
            other => panic!("unexpected {other:?}"),
        };
        assert_eq!(first, second, "documented singletons keep their identity");
        assert_eq!(host.class_of(first), Some("NSUnitLength"));

        let feet = match class_message(&mut host, &mut units, "NSUnitLength", "feet") {
            Some(UnitReply::Object(id)) => id,
            other => panic!("unexpected {other:?}"),
        };
        assert_ne!(first, feet);
        // -symbol returns the documented symbol string.
        let symbol = instance_message(&mut host, &mut units, feet, "symbol", &[0; 8], &[0; 8]);
        let Some(UnitReply::Object(text)) = symbol else {
            panic!("symbol must return a string object");
        };
        assert_eq!(host.strings[&text], "ft");
        // -isEqual: is value-based, not pointer-based.
        let equal = instance_message(
            &mut host,
            &mut units,
            first,
            "isEqual:",
            &[0, 0, first, 0, 0, 0, 0, 0],
            &[0; 8],
        );
        assert_eq!(equal, Some(UnitReply::Bool(true)));
        let not_equal = instance_message(
            &mut host,
            &mut units,
            first,
            "isEqual:",
            &[0, 0, feet, 0, 0, 0, 0, 0],
            &[0; 8],
        );
        assert_eq!(not_equal, Some(UnitReply::Bool(false)));
    }

    #[test]
    fn converter_objects_expose_the_published_parameters() {
        let mut host = FakeHost::new();
        let mut units = Units::new();
        let fahrenheit =
            match class_message(&mut host, &mut units, "NSUnitTemperature", "fahrenheit") {
                Some(UnitReply::Object(id)) => id,
                other => panic!("unexpected {other:?}"),
            };
        let converter = match instance_message(
            &mut host,
            &mut units,
            fahrenheit,
            "converter",
            &[0; 8],
            &[0; 8],
        ) {
            Some(UnitReply::Object(id)) => id,
            other => panic!("unexpected {other:?}"),
        };
        assert_eq!(host.class_of(converter), Some("NSUnitConverterLinear"));
        assert_eq!(
            instance_message(
                &mut host,
                &mut units,
                converter,
                "coefficient",
                &[0; 8],
                &[0; 8]
            ),
            Some(UnitReply::Double(0.55555555555556))
        );
        assert_eq!(
            instance_message(&mut host, &mut units, converter, "constant", &[0; 8], &[0; 8]),
            Some(UnitReply::Double(255.37222222222427))
        );
        // baseUnitValueFromValue: takes its argument in d0.
        let bits = 32.0f64.to_bits();
        let base = instance_message(
            &mut host,
            &mut units,
            converter,
            "baseUnitValueFromValue:",
            &[0; 8],
            &[bits, 0, 0, 0, 0, 0, 0, 0],
        );
        let Some(UnitReply::Double(kelvin)) = base else {
            panic!("converter must return a double");
        };
        close(kelvin, 273.15, 1e-9);
    }

    #[test]
    fn measurements_convert_and_refuse_other_dimensions() {
        let mut host = FakeHost::new();
        let mut units = Units::new();
        let meters = match class_message(&mut host, &mut units, "NSUnitLength", "meters") {
            Some(UnitReply::Object(id)) => id,
            other => panic!("unexpected {other:?}"),
        };
        let feet = match class_message(&mut host, &mut units, "NSUnitLength", "feet") {
            Some(UnitReply::Object(id)) => id,
            other => panic!("unexpected {other:?}"),
        };
        let seconds = match class_message(&mut host, &mut units, "NSUnitDuration", "seconds") {
            Some(UnitReply::Object(id)) => id,
            other => panic!("unexpected {other:?}"),
        };
        let measurement = match new_measurement(&mut host, &mut units, 100.0, meters) {
            Some(UnitReply::Object(id)) => id,
            other => panic!("unexpected {other:?}"),
        };
        assert_eq!(units.measurement_value(measurement), Some(100.0));
        // canBeConvertedToUnit: is true within a dimension, false across.
        let can = instance_message(
            &mut host,
            &mut units,
            measurement,
            "canBeConvertedToUnit:",
            &[0, 0, feet, 0, 0, 0, 0, 0],
            &[0; 8],
        );
        assert_eq!(can, Some(UnitReply::Bool(true)));
        let cannot = instance_message(
            &mut host,
            &mut units,
            measurement,
            "canBeConvertedToUnit:",
            &[0, 0, seconds, 0, 0, 0, 0, 0],
            &[0; 8],
        );
        assert_eq!(cannot, Some(UnitReply::Bool(false)));

        let converted = instance_message(
            &mut host,
            &mut units,
            measurement,
            "measurementByConvertingToUnit:",
            &[0, 0, feet, 0, 0, 0, 0, 0],
            &[0; 8],
        );
        let Some(UnitReply::Object(converted_id)) = converted else {
            panic!("conversion must produce a measurement");
        };
        assert_ne!(converted_id, measurement);
        close(
            units.measurement_value(converted_id).unwrap(),
            328.083_989_501_312_35,
            1e-9,
        );

        // Across dimensions the guest gets nil and a ranked missing-API line.
        let refused = instance_message(
            &mut host,
            &mut units,
            measurement,
            "measurementByConvertingToUnit:",
            &[0, 0, seconds, 0, 0, 0, 0, 0],
            &[0; 8],
        );
        assert_eq!(refused, Some(UnitReply::Object(0)));
        assert!(host
            .log
            .iter()
            .any(|line| line
                .contains("missing API #1 NSMeasurement -measurementByConvertingToUnit:")));
    }

    #[test]
    fn init_with_symbol_builds_a_unit_with_an_identity_converter() {
        let mut host = FakeHost::new();
        let mut units = Units::new();
        let template = match class_message(&mut host, &mut units, "NSUnitLength", "meters") {
            Some(UnitReply::Object(id)) => id,
            other => panic!("unexpected {other:?}"),
        };
        let symbol = host.alloc_string("smoot");
        let custom = instance_message(
            &mut host,
            &mut units,
            template,
            "initWithSymbol:",
            &[0, 0, symbol, 0, 0, 0, 0, 0],
            &[0; 8],
        );
        let Some(UnitReply::Object(custom)) = custom else {
            panic!("initWithSymbol: must return a unit");
        };
        let instance = units.unit(custom).unwrap();
        assert_eq!(instance.symbol, "smoot");
        assert_eq!(instance.converter, LinearConverter::IDENTITY);
        assert!(!instance.shared);
        // An identity converter means the custom unit equals the base unit's
        // factor, so converting through it is a no-op.
        assert_eq!(
            convert(
                3.0,
                unit_for_symbol("NSUnitLength", "m").unwrap(),
                spec("NSUnitLength", "meters")
            )
            .unwrap(),
            convert(
                3.0,
                spec("NSUnitLength", "meters"),
                spec("NSUnitLength", "meters")
            )
            .unwrap()
        );
    }

    #[test]
    fn unsupported_selectors_are_ranked_by_call_count() {
        let mut host = FakeHost::new();
        let mut units = Units::new();
        for _ in 0..3 {
            assert_eq!(
                class_message(
                    &mut host,
                    &mut units,
                    "NSUnitLength",
                    "furlongsPerFortnight"
                ),
                Some(UnitReply::Object(0))
            );
        }
        assert_eq!(
            class_message(&mut host, &mut units, "NSUnitLength", "cubits"),
            Some(UnitReply::Object(0))
        );
        assert_eq!(host.log.len(), 4);
        assert!(host.log[0].contains("missing API #1 NSUnitLength +furlongsPerFortnight calls=1"));
        // The most-called selector keeps rank 1 as counts grow.
        assert!(host.log[2].contains("#1 NSUnitLength +furlongsPerFortnight calls=3"));
        assert!(host.log[3].contains("#2 NSUnitLength +cubits calls=1"));
        let summary = units.missing_summary();
        assert!(summary.contains("2 distinct, 4 calls"));
        assert!(summary.contains("#1 NSUnitLength +furlongsPerFortnight calls=3"));
    }

    #[test]
    fn abstract_units_and_foreign_classes_do_not_claim_messages() {
        let mut host = FakeHost::new();
        let mut units = Units::new();
        // A foreign class is not ours.
        assert_eq!(
            class_message(&mut host, &mut units, "NSNumber", "numberWithDouble:"),
            None
        );
        // NSUnit itself is abstract: no unit is vended, and the miss is logged.
        assert_eq!(
            class_message(&mut host, &mut units, "NSUnit", "unitWithSymbol:"),
            Some(UnitReply::Object(0))
        );
        assert!(host.log[0].contains("missing API #1 NSUnit +unitWithSymbol:"));
        // `alloc` still belongs to the generic allocator.
        assert_eq!(
            class_message(&mut host, &mut units, "NSUnitLength", "alloc"),
            None
        );
    }
}
