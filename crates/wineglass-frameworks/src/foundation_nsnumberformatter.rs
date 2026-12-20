//! `NSNumberFormatter` number formatting and parsing, independent of the guest
//! dispatch layer.
//!
//! Everything here is exact decimal string arithmetic: a value is converted to
//! its shortest decimal representation once, then multiplied, rounded, padded
//! and grouped on digit strings. No `format!("{:.3}")` and no float arithmetic
//! in the rounding path, so ties (`2.5 -> 2` under half-even) and values such
//! as `0.1` behave as documented instead of exposing binary-double noise.
//!
//! Scope: styles `none`, `decimal`, `currency`, `percent` and `scientific`,
//! integer/fraction digit limits, significant digits, all seven rounding modes,
//! grouping, prefixes/suffixes, and parsing. Styles that need locale word data
//! (`spellOut`, `ordinal`, `currencyPlural`) and format-pattern prefixes are
//! not implemented; they return `None` and emit a ranked missing-API line via
//! [`note_missing`] rather than inventing output.

use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};

/// `NSNumberFormatterStyle` values used by the guest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    /// `NSNumberFormatterNoStyle`: an integer representation.
    None,
    /// `NSNumberFormatterDecimalStyle`.
    Decimal,
    /// `NSNumberFormatterCurrencyStyle`.
    Currency,
    /// `NSNumberFormatterPercentStyle`.
    Percent,
    /// `NSNumberFormatterScientificStyle`.
    Scientific,
}

impl Style {
    /// Maps the Foundation enum value; unknown values fall back to `None`,
    /// which is what `NSNumberFormatterNoStyle` means.
    pub fn from_raw(raw: i64) -> Self {
        match raw {
            1 => Self::Decimal,
            2 => Self::Currency,
            3 => Self::Percent,
            4 => Self::Scientific,
            _ => Self::None,
        }
    }

    pub fn as_raw(self) -> i64 {
        match self {
            Self::None => 0,
            Self::Decimal => 1,
            Self::Currency => 2,
            Self::Percent => 3,
            Self::Scientific => 4,
        }
    }
}

/// `NSNumberFormatterRoundingMode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoundingMode {
    Ceiling,
    Floor,
    Down,
    Up,
    HalfEven,
    HalfDown,
    HalfUp,
}

impl RoundingMode {
    /// `NSNumberFormatterRoundCeiling` is 0 in Foundation and the modes run in
    /// that order; unknown values keep the documented default, half-even.
    pub fn from_raw(raw: i64) -> Self {
        match raw {
            0 => Self::Ceiling,
            1 => Self::Floor,
            2 => Self::Down,
            3 => Self::Up,
            5 => Self::HalfDown,
            6 => Self::HalfUp,
            _ => Self::HalfEven,
        }
    }

    pub fn as_raw(self) -> i64 {
        match self {
            Self::Ceiling => 0,
            Self::Floor => 1,
            Self::Down => 2,
            Self::Up => 3,
            Self::HalfEven => 4,
            Self::HalfDown => 5,
            Self::HalfUp => 6,
        }
    }
}

/// Separators and symbols the formatter needs. Kept explicit instead of
/// consulting an ICU database: the guest path supplies these from `NSLocale`
/// when it has them, and the en_US defaults are what the documented style
/// table uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocaleSymbols {
    pub decimal_separator: String,
    pub grouping_separator: String,
    pub currency_symbol: String,
    pub currency_code: String,
    pub percent_symbol: String,
    pub minus_sign: String,
    pub plus_sign: String,
}

impl Default for LocaleSymbols {
    fn default() -> Self {
        Self {
            decimal_separator: ".".into(),
            grouping_separator: ",".into(),
            currency_symbol: "$".into(),
            currency_code: "USD".into(),
            percent_symbol: "%".into(),
            minus_sign: "-".into(),
            plus_sign: "+".into(),
        }
    }
}

/// A number as the guest hands it over: an `NSNumber`-style value.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Number {
    Int(i64),
    UInt(u64),
    Float(f64),
}

impl Number {
    /// A value's magnitude as exact decimal, or `None` for NaN/infinity, which
    /// `NSNumberFormatter` does not format as a grouped number here.
    fn decimal(self) -> Option<Decimal> {
        match self {
            Self::Int(v) => Some(Decimal::from_i64(v)),
            Self::UInt(v) => Some(Decimal::from_u64(v)),
            Self::Float(v) => Decimal::from_f64(v),
        }
    }
}

/// Exact decimal: sign, integer digits without leading zeros, fraction digits
/// without trailing zeros.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Decimal {
    negative: bool,
    int: String,
    frac: String,
}

impl Decimal {
    fn from_u64(value: u64) -> Self {
        Self {
            negative: false,
            int: value.to_string(),
            frac: String::new(),
        }
    }

    fn from_i64(value: i64) -> Self {
        let negative = value < 0;
        let magnitude = value.unsigned_abs();
        Self {
            negative,
            int: magnitude.to_string(),
            frac: String::new(),
        }
    }

    /// Uses the shortest round-trip decimal form, which is what a user sees
    /// from `NSNumber` and avoids printing `0.1000000000000000055`.
    fn from_f64(value: f64) -> Option<Self> {
        if !value.is_finite() {
            return None;
        }
        let negative = value.is_sign_negative() && value != 0.0;
        let text = format!("{}", value.abs());
        let mut parts = text.splitn(2, '.');
        let int = parts
            .next()
            .unwrap_or("0")
            .trim_start_matches('0')
            .to_string();
        let int = if int.is_empty() { "0".to_string() } else { int };
        let frac = parts.next().unwrap_or("").trim_end_matches('0').to_string();
        Some(Self {
            negative,
            int,
            frac,
        })
    }

    fn is_zero(&self) -> bool {
        self.int == "0" && self.frac.is_empty()
    }

    /// Multiplies by a power of ten by moving the decimal point, which is
    /// exact; the percent style needs this and must not use `value * 100.0`.
    fn shift_left(&mut self, places: usize) {
        if self.is_zero() {
            return;
        }
        let mut digits: Vec<u8> = self.int.bytes().chain(self.frac.bytes()).collect();
        let point = self.int.len() + places;
        while digits.len() < point {
            digits.push(b'0');
        }
        let int: String = digits[..point.min(digits.len())]
            .iter()
            .map(|b| *b as char)
            .collect();
        let frac: String = if point < digits.len() {
            digits[point..].iter().map(|b| *b as char).collect()
        } else {
            String::new()
        };
        let int = int.trim_start_matches('0');
        self.int = if int.is_empty() {
            "0".to_string()
        } else {
            int.to_string()
        };
        self.frac = frac.trim_end_matches('0').to_string();
    }

    /// Digit string with an implicit decimal point after `int.len()` digits.
    fn digits(&self) -> Vec<u8> {
        self.int.bytes().chain(self.frac.bytes()).collect()
    }

    /// Rebuilds from a digit vector and a decimal point offset.
    fn from_digits(negative: bool, digits: &[u8], point: usize) -> Self {
        let point = point.min(digits.len());
        let int_raw: String = digits[..point].iter().map(|b| *b as char).collect();
        let frac_raw: String = digits[point..].iter().map(|b| *b as char).collect();
        let int = int_raw.trim_start_matches('0');
        Self {
            negative,
            int: if int.is_empty() {
                "0".to_string()
            } else {
                int.to_string()
            },
            frac: frac_raw.trim_end_matches('0').to_string(),
        }
    }

    /// Rounds so at most `keep` fraction digits remain, using `mode`.
    fn round_fraction(&mut self, keep: usize, mode: RoundingMode) {
        let digits = self.digits();
        let point = self.int.len();
        let keep_total = point + keep;
        if digits.len() <= keep_total {
            return;
        }
        let kept = &digits[..keep_total];
        let dropped = &digits[keep_total..];
        if should_increment(kept, dropped, self.negative, mode) {
            let (digits, point) = increment(kept, point);
            *self = Self::from_digits(self.negative, &digits, point);
        } else {
            *self = Self::from_digits(self.negative, kept, point);
        }
    }

    /// Rounds to at most `max_significant` significant digits.
    fn round_significant(&mut self, max_significant: usize, mode: RoundingMode) {
        if max_significant == 0 {
            return;
        }
        let digits = self.digits();
        // Leading zeros are not significant; the first non-zero digit starts
        // the count.
        let first = match digits.iter().position(|d| *d != b'0') {
            Some(first) => first,
            None => return,
        };
        let keep_total = first + max_significant;
        if digits.len() <= keep_total {
            return;
        }
        let point = self.int.len();
        let kept = &digits[..keep_total];
        let dropped = &digits[keep_total..];
        let (mut kept_digits, mut kept_point) =
            if should_increment(kept, dropped, self.negative, mode) {
                increment(kept, point)
            } else {
                (kept.to_vec(), point)
            };
        // Digits dropped from the left of the decimal point leave zeroes, not a
        // smaller number: 1234.5 to 3 significant digits is 1230.
        while kept_digits.len() < kept_point {
            kept_digits.push(b'0');
        }
        let _ = kept_point;
        *self = Self::from_digits(self.negative, &kept_digits, kept_point);
    }
}

/// Decides whether the kept digits must be incremented, given the digits being
/// dropped. `dropped` is never empty.
fn should_increment(kept: &[u8], dropped: &[u8], negative: bool, mode: RoundingMode) -> bool {
    let any_dropped = dropped.iter().any(|d| *d != b'0');
    if !any_dropped {
        return false;
    }
    let half_or_more = dropped[0] > b'5' || (dropped[0] == b'5');
    let exactly_half = dropped[0] == b'5' && dropped[1..].iter().all(|d| *d == b'0');
    let more_than_half = dropped[0] > b'5' || (dropped[0] == b'5' && !exactly_half);
    match mode {
        RoundingMode::Up => true,
        RoundingMode::Down => false,
        RoundingMode::Ceiling => !negative,
        RoundingMode::Floor => negative,
        RoundingMode::HalfUp => half_or_more,
        RoundingMode::HalfDown => more_than_half,
        RoundingMode::HalfEven => {
            if more_than_half {
                true
            } else if exactly_half {
                // Round to the even neighbour: increment only when the last
                // kept digit is odd.
                kept.last().map(|d| (*d - b'0') % 2 == 1).unwrap_or(false)
            } else {
                false
            }
        }
    }
}

/// Adds one to the kept digit string, returning the new digits and point.
fn increment(kept: &[u8], point: usize) -> (Vec<u8>, usize) {
    let mut digits: Vec<u8> = kept.to_vec();
    let mut index = digits.len();
    loop {
        if index == 0 {
            // Carry out of the most significant digit widens the number.
            digits.insert(0, b'1');
            return (digits, point + 1);
        }
        index -= 1;
        if digits[index] == b'9' {
            digits[index] = b'0';
        } else {
            digits[index] += 1;
            return (digits, point);
        }
    }
}

/// `NSNumberFormatter` state and behaviour for the covered call set.
#[derive(Debug, Clone)]
pub struct NumberFormatter {
    style: Style,
    locale: LocaleSymbols,
    minimum_integer_digits: i64,
    maximum_integer_digits: i64,
    minimum_fraction_digits: i64,
    maximum_fraction_digits: i64,
    uses_grouping_separator: bool,
    grouping_size: i64,
    secondary_grouping_size: i64,
    uses_significant_digits: bool,
    minimum_significant_digits: i64,
    maximum_significant_digits: i64,
    always_shows_decimal_separator: bool,
    rounding_mode: RoundingMode,
    positive_prefix: Option<String>,
    positive_suffix: Option<String>,
    negative_prefix: Option<String>,
    negative_suffix: Option<String>,
}

impl Default for NumberFormatter {
    fn default() -> Self {
        let mut formatter = Self {
            style: Style::None,
            locale: LocaleSymbols::default(),
            // Documented defaults for a fresh formatter.
            minimum_integer_digits: 0,
            maximum_integer_digits: 42,
            minimum_fraction_digits: 0,
            maximum_fraction_digits: 0,
            uses_grouping_separator: true,
            grouping_size: 3,
            secondary_grouping_size: 0,
            uses_significant_digits: false,
            minimum_significant_digits: 1,
            maximum_significant_digits: 6,
            always_shows_decimal_separator: false,
            rounding_mode: RoundingMode::HalfEven,
            positive_prefix: None,
            positive_suffix: None,
            negative_prefix: None,
            negative_suffix: None,
        };
        formatter.apply_style_defaults();
        formatter
    }
}

impl NumberFormatter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn style(&self) -> Style {
        self.style
    }

    /// Changing the style applies that style's property defaults, as
    /// `NSNumberFormatter` documents ("styles are essentially predetermined
    /// sets of values for certain properties").
    pub fn set_style(&mut self, style: Style) {
        self.style = style;
        self.apply_style_defaults();
    }

    fn apply_style_defaults(&mut self) {
        // Fraction digits follow the documented style examples:
        // decimal 1234.5678 -> 1,234.568, currency 1234.5678 -> $1,234.57,
        // percent 0.123 -> 12%, none 1234.5678 -> 1235.
        let (min_frac, max_frac) = match self.style {
            Style::None => (0, 0),
            Style::Decimal => (0, 3),
            Style::Currency => (2, 2),
            Style::Percent => (0, 0),
            Style::Scientific => (0, 7),
        };
        self.minimum_fraction_digits = min_frac;
        self.maximum_fraction_digits = max_frac;
        // The documented style table shows `none` as "1235" for 1234.5678 -
        // an integer representation with no grouping separator.
        self.uses_grouping_separator = self.style != Style::None;
        self.positive_prefix = None;
        self.positive_suffix = None;
        self.negative_prefix = None;
        self.negative_suffix = None;
    }

    pub fn locale(&self) -> &LocaleSymbols {
        &self.locale
    }

    pub fn set_locale(&mut self, locale: LocaleSymbols) {
        self.locale = locale;
    }

    pub fn minimum_integer_digits(&self) -> i64 {
        self.minimum_integer_digits
    }

    pub fn set_minimum_integer_digits(&mut self, digits: i64) {
        self.minimum_integer_digits = digits.clamp(0, 42);
    }

    pub fn maximum_integer_digits(&self) -> i64 {
        self.maximum_integer_digits
    }

    pub fn set_maximum_integer_digits(&mut self, digits: i64) {
        self.maximum_integer_digits = digits.clamp(0, 42);
    }

    pub fn minimum_fraction_digits(&self) -> i64 {
        self.minimum_fraction_digits
    }

    pub fn set_minimum_fraction_digits(&mut self, digits: i64) {
        let digits = digits.clamp(0, 20);
        self.minimum_fraction_digits = digits;
        // ICU's digit-limit invariant, which `NSNumberFormatter` inherits:
        // `minimumFractionDigits` must be <= `maximumFractionDigits`, so
        // raising the minimum above the maximum raises the maximum too.
        if self.maximum_fraction_digits < digits {
            self.maximum_fraction_digits = digits;
        }
    }

    pub fn maximum_fraction_digits(&self) -> i64 {
        self.maximum_fraction_digits
    }

    pub fn set_maximum_fraction_digits(&mut self, digits: i64) {
        let digits = digits.clamp(0, 20);
        self.maximum_fraction_digits = digits;
        // The other half of the same invariant: lowering the maximum below
        // the minimum lowers the minimum to match.
        if self.minimum_fraction_digits > digits {
            self.minimum_fraction_digits = digits;
        }
    }

    pub fn uses_grouping_separator(&self) -> bool {
        self.uses_grouping_separator
    }

    pub fn set_uses_grouping_separator(&mut self, uses: bool) {
        self.uses_grouping_separator = uses;
    }

    pub fn grouping_size(&self) -> i64 {
        self.grouping_size
    }

    pub fn set_grouping_size(&mut self, size: i64) {
        self.grouping_size = size.clamp(0, 20);
    }

    pub fn secondary_grouping_size(&self) -> i64 {
        self.secondary_grouping_size
    }

    pub fn set_secondary_grouping_size(&mut self, size: i64) {
        self.secondary_grouping_size = size.clamp(0, 20);
    }

    pub fn uses_significant_digits(&self) -> bool {
        self.uses_significant_digits
    }

    pub fn set_uses_significant_digits(&mut self, uses: bool) {
        self.uses_significant_digits = uses;
    }

    pub fn minimum_significant_digits(&self) -> i64 {
        self.minimum_significant_digits
    }

    pub fn set_minimum_significant_digits(&mut self, digits: i64) {
        self.minimum_significant_digits = digits.clamp(1, 20);
    }

    pub fn maximum_significant_digits(&self) -> i64 {
        self.maximum_significant_digits
    }

    pub fn set_maximum_significant_digits(&mut self, digits: i64) {
        self.maximum_significant_digits = digits.clamp(1, 20);
    }

    pub fn always_shows_decimal_separator(&self) -> bool {
        self.always_shows_decimal_separator
    }

    pub fn set_always_shows_decimal_separator(&mut self, always: bool) {
        self.always_shows_decimal_separator = always;
    }

    pub fn rounding_mode(&self) -> RoundingMode {
        self.rounding_mode
    }

    pub fn set_rounding_mode(&mut self, mode: RoundingMode) {
        self.rounding_mode = mode;
    }

    pub fn positive_prefix(&self) -> String {
        let mut prefix = self.positive_prefix.clone().unwrap_or_default();
        prefix.push_str(&self.style_prefix(false));
        prefix
    }

    pub fn set_positive_prefix(&mut self, prefix: impl Into<String>) {
        self.positive_prefix = Some(prefix.into());
    }

    pub fn positive_suffix(&self) -> String {
        let mut suffix = self.positive_suffix.clone().unwrap_or_default();
        suffix.push_str(&self.style_suffix(false));
        suffix
    }

    pub fn set_positive_suffix(&mut self, suffix: impl Into<String>) {
        self.positive_suffix = Some(suffix.into());
    }

    pub fn negative_prefix(&self) -> String {
        // Default is the locale minus sign before the style symbol, giving
        // "-$12.35" for the currency style.
        let mut prefix = self
            .negative_prefix
            .clone()
            .unwrap_or_else(|| self.locale.minus_sign.clone());
        prefix.push_str(&self.style_prefix(true));
        prefix
    }

    pub fn set_negative_prefix(&mut self, prefix: impl Into<String>) {
        self.negative_prefix = Some(prefix.into());
    }

    pub fn negative_suffix(&self) -> String {
        let mut suffix = self.negative_suffix.clone().unwrap_or_default();
        suffix.push_str(&self.style_suffix(true));
        suffix
    }

    pub fn set_negative_suffix(&mut self, suffix: impl Into<String>) {
        self.negative_suffix = Some(suffix.into());
    }

    /// The style's own affixes, before any sign. Currency and percent styles
    /// carry their symbol; decimals carry nothing.
    fn style_prefix(&self, _negative: bool) -> String {
        match self.style {
            Style::Currency => self.locale.currency_symbol.clone(),
            _ => String::new(),
        }
    }

    fn style_suffix(&self, _negative: bool) -> String {
        match self.style {
            Style::Percent => self.locale.percent_symbol.clone(),
            _ => String::new(),
        }
    }

    /// `stringFromNumber:` for the covered styles. `None` means "cannot format
    /// this value" (NaN/infinity, or an unimplemented style), and the caller
    /// should surface `NSNumberFormatter` failure rather than a fake string.
    pub fn string_from_number(&self, number: Number) -> Option<String> {
        let mut decimal = number.decimal()?;
        match self.style {
            Style::Scientific => return self.format_scientific(&decimal),
            Style::Percent => decimal.shift_left(2),
            _ => {}
        }

        if self.uses_significant_digits {
            decimal.round_significant(self.maximum_significant_digits as usize, self.rounding_mode);
        } else {
            decimal.round_fraction(self.maximum_fraction_digits as usize, self.rounding_mode);
        }

        // maximumIntegerDigits drops digits from the left, as documented
        // (12345 with a maximum of 3 formats as 345).
        let max_int = self.maximum_integer_digits.max(0) as usize;
        if max_int > 0 && decimal.int.len() > max_int {
            decimal.int = decimal.int[decimal.int.len() - max_int..].to_string();
        }

        let mut integer = decimal.int.clone();
        if (self.minimum_integer_digits.max(0) as usize) > integer.len() {
            let pad = self.minimum_integer_digits.max(0) as usize - integer.len();
            integer = format!("{}{}", "0".repeat(pad), integer);
        }
        if self.uses_grouping_separator && self.grouping_size > 0 {
            integer = self.group_digits(&integer);
        }

        let mut fraction = decimal.frac.clone();
        let min_frac = self.minimum_fraction_digits.max(0) as usize;
        if fraction.len() < min_frac {
            fraction.push_str(&"0".repeat(min_frac - fraction.len()));
        }

        let mut body = integer;
        if !fraction.is_empty() {
            body.push_str(&self.locale.decimal_separator);
            body.push_str(&fraction);
        } else if self.always_shows_decimal_separator || min_frac > 0 {
            body.push_str(&self.locale.decimal_separator);
        }

        let negative = decimal.negative && !decimal.is_zero();
        let (prefix, suffix) = if negative {
            (self.negative_prefix(), self.negative_suffix())
        } else {
            (self.positive_prefix(), self.positive_suffix())
        };
        Some(format!("{prefix}{body}{suffix}"))
    }

    /// Groups integer digits from the right, honouring a secondary group size
    /// when one is set (Indian-style 12,34,567).
    fn group_digits(&self, digits: &str) -> String {
        let size = self.grouping_size.max(0) as usize;
        let secondary = self.secondary_grouping_size.max(0) as usize;
        if size == 0 || digits.len() <= size {
            return digits.to_string();
        }
        let bytes = digits.as_bytes();
        let mut groups: Vec<&str> = Vec::new();
        let mut end = bytes.len();
        let mut current = size;
        loop {
            let start = end.saturating_sub(current);
            groups.push(&digits[start..end]);
            end = start;
            if end == 0 {
                break;
            }
            if secondary > 0 {
                current = secondary;
            }
        }
        groups.reverse();
        groups.join(&self.locale.grouping_separator)
    }

    /// `NSNumberFormatterScientificStyle`: one digit before the decimal
    /// separator and the exponent as `E<n>`, matching the documented
    /// `1.2345678E3` for 1234.5678.
    fn format_scientific(&self, decimal: &Decimal) -> Option<String> {
        if decimal.is_zero() {
            return Some("0E0".to_string());
        }
        let digits = decimal.digits();
        let first = digits.iter().position(|d| *d != b'0')?;
        let exponent = decimal.int.len() as i64 - first as i64 - 1;
        let mut mantissa: Vec<u8> = digits[first..].to_vec();
        while mantissa.last() == Some(&b'0') {
            mantissa.pop();
        }
        let max_frac = self.maximum_fraction_digits.max(0) as usize;
        if mantissa.len() > max_frac + 1 {
            let kept = &mantissa[..max_frac + 1];
            let dropped = &mantissa[max_frac + 1..];
            let negative = decimal.negative;
            mantissa = if should_increment(kept, dropped, negative, self.rounding_mode) {
                let (digits, point) = increment(kept, 1);
                // A carry can widen the mantissa to two digits; renormalise.
                if point > 1 {
                    let mut shifted = digits;
                    shifted.truncate(1);
                    return self.finish_scientific(decimal.negative, &shifted, exponent + 1);
                }
                digits
            } else {
                kept.to_vec()
            };
        }
        self.finish_scientific(decimal.negative, &mantissa, exponent)
    }

    fn finish_scientific(&self, negative: bool, mantissa: &[u8], exponent: i64) -> Option<String> {
        let first: String = mantissa
            .first()
            .map(|b| (*b as char).to_string())
            .unwrap_or_else(|| "0".to_string());
        let rest: String = mantissa[1..].iter().map(|b| *b as char).collect();
        let mut body = first;
        if !rest.is_empty() || self.always_shows_decimal_separator {
            body.push_str(&self.locale.decimal_separator);
            body.push_str(&rest);
        }
        body.push('E');
        body.push_str(&exponent.to_string());
        let (prefix, suffix) = if negative {
            (self.negative_prefix(), self.negative_suffix())
        } else {
            (self.positive_prefix(), self.positive_suffix())
        };
        Some(format!("{prefix}{body}{suffix}"))
    }

    /// `numberFromString:`. Accepts optional affixes the formatter itself
    /// produces (currency symbol, percent symbol, sign, grouping separators)
    /// plus a plain decimal; anything else fails rather than guessing.
    pub fn number_from_string(&self, text: &str) -> Option<Number> {
        let mut rest = text.trim();
        if rest.is_empty() {
            return None;
        }
        let mut negative = false;
        let mut positive = false;
        let positive_prefix = self.positive_prefix();
        let negative_prefix = self.negative_prefix();
        let positive_suffix = self.positive_suffix();
        let negative_suffix = self.negative_suffix();
        // Affixes: currency prefix, then a sign, or a sign then currency.
        for _ in 0..3 {
            let symbols = [
                self.locale.currency_symbol.as_str(),
                self.locale.plus_sign.as_str(),
                self.locale.minus_sign.as_str(),
                positive_prefix.as_str(),
                negative_prefix.as_str(),
            ];
            let mut matched = None;
            for symbol in symbols {
                if !symbol.is_empty() && rest.starts_with(symbol) {
                    matched = Some(symbol.len());
                    if symbol == self.locale.minus_sign {
                        negative = true;
                    } else if symbol == self.locale.plus_sign {
                        positive = true;
                    }
                    break;
                }
            }
            match matched {
                Some(len) => rest = &rest[len..],
                None => break,
            }
        }
        let _ = positive;
        let mut percent = false;
        let mut end = rest;
        for symbol in [
            self.locale.percent_symbol.as_str(),
            positive_suffix.as_str(),
            negative_suffix.as_str(),
        ] {
            if !symbol.is_empty() && end.ends_with(symbol) {
                if symbol == self.locale.percent_symbol {
                    percent = true;
                }
                end = &end[..end.len() - symbol.len()];
            }
        }
        let end = end.trim();
        if end.is_empty() {
            return None;
        }
        // A trailing minus is a common locale layout for negative values.
        let end = match end.strip_suffix(&self.locale.minus_sign) {
            Some(stripped) if !self.locale.minus_sign.is_empty() => {
                negative = true;
                stripped.trim()
            }
            _ => end,
        };
        let mut cleaned = end.to_string();
        if self.uses_grouping_separator && !self.locale.grouping_separator.is_empty() {
            cleaned = cleaned.replace(&self.locale.grouping_separator, "");
        }
        let decimal_text = if self.locale.decimal_separator == "." {
            cleaned
        } else {
            cleaned.replace(&self.locale.decimal_separator, ".")
        };
        if decimal_text.is_empty() {
            return None;
        }
        if let Ok(value) = decimal_text.parse::<i64>() {
            // Integer text keeps integer identity unless the style scales it.
            let scaled = if percent {
                return Some(Number::Float(value as f64 / 100.0));
            } else {
                value
            };
            return Some(Number::Int(if negative { -scaled } else { scaled }));
        }
        let value: f64 = decimal_text.parse().ok()?;
        let signed = if negative { -value } else { value };
        Some(Number::Float(if percent { signed / 100.0 } else { signed }))
    }
}

/// Features the module deliberately does not implement, ranked by how often a
/// guest app is expected to need them (1 = most likely). Callers log the line
/// instead of returning fabricated output.
pub const MISSING_APIS: &[(&str, u8)] = &[
    ("spellOut style", 1),
    ("ordinal style", 2),
    ("currencyISOCode style", 3),
    ("currencyAccounting style", 4),
    ("currencyPlural style", 5),
    ("format pattern affixes", 6),
];

/// Rank for a feature name, or `None` when the feature is not in the table.
pub fn missing_rank(feature: &str) -> Option<u8> {
    MISSING_APIS
        .iter()
        .find(|(name, _)| *name == feature)
        .map(|(_, rank)| *rank)
}

const MISSING_LOG_LIMIT: usize = 64;
static MISSING_LOGS: AtomicUsize = AtomicUsize::new(0);

/// One capped diagnostic line per unsupported feature. Only the source-defined
/// feature name and its rank are printed, never a value or a user string.
pub fn note_missing(feature: &str) {
    if MISSING_LOGS.fetch_add(1, Ordering::Relaxed) >= MISSING_LOG_LIMIT {
        return;
    }
    match missing_rank(feature) {
        Some(rank) => {
            eprintln!("[wineglass:nsnumberformatter] missing-api rank={rank} feature={feature}")
        }
        None => {
            eprintln!("[wineglass:nsnumberformatter] missing-api rank=unknown feature={feature}")
        }
    }
}

/// Style from a raw `NSNumberFormatterStyle` value, noting unsupported styles
/// so the guest log shows the gap once instead of silently formatting wrong.
pub fn style_from_guest(raw: i64) -> Style {
    match raw {
        5 => {
            note_missing("spellOut style");
            Style::None
        }
        6 => {
            note_missing("ordinal style");
            Style::None
        }
        7 => {
            note_missing("currencyISOCode style");
            Style::Currency
        }
        8 => {
            note_missing("currencyAccounting style");
            Style::Currency
        }
        9 => {
            note_missing("currencyPlural style");
            Style::Currency
        }
        other => Style::from_raw(other),
    }
}

impl fmt::Display for NumberFormatter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "NumberFormatter(style={:?}, max_fraction={}, grouping={}, rounding={:?})",
            self.style, self.maximum_fraction_digits, self.grouping_size, self.rounding_mode
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn format(formatter: &NumberFormatter, value: Number) -> String {
        formatter
            .string_from_number(value)
            .expect("covered styles must format finite numbers")
    }

    fn styled(style: Style) -> NumberFormatter {
        let mut formatter = NumberFormatter::new();
        formatter.set_style(style);
        formatter
    }

    /// The documented style table for en_US, one assertion per style.
    #[test]
    fn documented_style_table_en_us() {
        assert_eq!(
            format(&styled(Style::None), Number::Float(1234.5678)),
            "1235"
        );
        assert_eq!(
            format(&styled(Style::Decimal), Number::Float(1234.5678)),
            "1,234.568"
        );
        assert_eq!(format(&styled(Style::Percent), Number::Float(0.123)), "12%");
        assert_eq!(
            format(&styled(Style::Scientific), Number::Float(1234.5678)),
            "1.2345678E3"
        );
        assert_eq!(
            format(&styled(Style::Currency), Number::Float(1234.5678)),
            "$1,234.57"
        );
    }

    /// Documented digit-limit behaviour: minimum pads, maximum drops leading
    /// digits (12345 with a maximum of 3 is 345).
    #[test]
    fn digit_limits_follow_the_documentation() {
        let mut formatter = styled(Style::None);
        assert_eq!(formatter.maximum_integer_digits(), 42);
        assert_eq!(formatter.minimum_integer_digits(), 0);
        assert_eq!(format(&formatter, Number::Int(123)), "123");
        formatter.set_minimum_integer_digits(5);
        assert_eq!(format(&formatter, Number::Int(123)), "00123");
        formatter.set_minimum_integer_digits(0);
        formatter.set_maximum_integer_digits(3);
        assert_eq!(format(&formatter, Number::Int(12345)), "345");

        let mut formatter = styled(Style::None);
        assert_eq!(format(&formatter, Number::Float(123.456)), "123");
        formatter.set_minimum_fraction_digits(5);
        assert_eq!(format(&formatter, Number::Float(123.456)), "123.45600");
        formatter.set_minimum_fraction_digits(0);
        formatter.set_maximum_fraction_digits(2);
        assert_eq!(format(&formatter, Number::Float(123.456)), "123.46");
    }

    /// All seven rounding modes, positive and negative, at an exact tie and at
    /// a value just past it. Hand-computed: 2.5 is the tie, 2.51 and 2.49 the
    /// neighbours.
    #[test]
    fn rounding_modes_at_ties() {
        let cases = [
            (RoundingMode::HalfEven, "2", "-2", "3", "2"),
            (RoundingMode::HalfUp, "3", "-3", "3", "2"),
            (RoundingMode::HalfDown, "2", "-2", "3", "2"),
            (RoundingMode::Ceiling, "3", "-2", "3", "3"),
            (RoundingMode::Floor, "2", "-3", "2", "2"),
            (RoundingMode::Down, "2", "-2", "2", "2"),
            (RoundingMode::Up, "3", "-3", "3", "3"),
        ];
        for (mode, tie, tie_neg, just_over, just_under) in cases {
            let mut formatter = styled(Style::None);
            formatter.set_rounding_mode(mode);
            assert_eq!(format(&formatter, Number::Float(2.5)), tie, "{mode:?} 2.5");
            assert_eq!(
                format(&formatter, Number::Float(-2.5)),
                tie_neg,
                "{mode:?} -2.5"
            );
            assert_eq!(
                format(&formatter, Number::Float(2.51)),
                just_over,
                "{mode:?} 2.51"
            );
            assert_eq!(
                format(&formatter, Number::Float(2.49)),
                just_under,
                "{mode:?} 2.49"
            );
        }
    }

    /// Half-even must consider the parity of the kept digit, not always round
    /// down: 3.5 -> 4 and 2.5 -> 2.
    #[test]
    fn half_even_uses_kept_digit_parity() {
        let mut formatter = styled(Style::None);
        formatter.set_rounding_mode(RoundingMode::HalfEven);
        assert_eq!(format(&formatter, Number::Float(3.5)), "4");
        assert_eq!(format(&formatter, Number::Float(2.5)), "2");
        assert_eq!(format(&formatter, Number::Float(0.5)), "0");
        assert_eq!(format(&formatter, Number::Float(1.5)), "2");
    }

    /// Grouping: default size 3, configurable size, disabled separator, and a
    /// secondary group size.
    #[test]
    fn grouping_family() {
        let mut formatter = styled(Style::Decimal);
        assert_eq!(format(&formatter, Number::Int(1234567)), "1,234,567");
        assert_eq!(format(&formatter, Number::Int(999)), "999");
        formatter.set_grouping_size(4);
        assert_eq!(format(&formatter, Number::Int(123456789)), "1,2345,6789");
        formatter.set_grouping_size(3);
        formatter.set_uses_grouping_separator(false);
        assert_eq!(format(&formatter, Number::Int(1234567)), "1234567");
        formatter.set_uses_grouping_separator(true);
        formatter.set_grouping_size(3);
        formatter.set_secondary_grouping_size(2);
        assert_eq!(format(&formatter, Number::Int(1234567)), "12,34,567");
    }

    /// Significant digits replace fraction-digit limits when enabled.
    #[test]
    fn significant_digits_family() {
        let mut formatter = styled(Style::None);
        formatter.set_uses_significant_digits(true);
        formatter.set_maximum_significant_digits(3);
        formatter.set_rounding_mode(RoundingMode::HalfUp);
        assert_eq!(format(&formatter, Number::Float(1234.5)), "1230");
        assert_eq!(format(&formatter, Number::Float(1.2345)), "1.23");
        assert_eq!(format(&formatter, Number::Float(0.0012345)), "0.00123");
        formatter.set_maximum_significant_digits(6);
        assert_eq!(format(&formatter, Number::Float(1.23456789)), "1.23457");
    }

    /// Percent style scales by 100 exactly, including values whose binary
    /// representation is not exact (0.07 * 100 must not be 7.000000000000001).
    #[test]
    fn percent_style_scales_exactly() {
        let formatter = styled(Style::Percent);
        assert_eq!(format(&formatter, Number::Float(0.07)), "7%");
        assert_eq!(format(&formatter, Number::Float(0.123)), "12%");
        assert_eq!(format(&formatter, Number::Float(1.0)), "100%");
        assert_eq!(format(&formatter, Number::Float(0.29)), "29%");
        let mut formatter = styled(Style::Percent);
        formatter.set_maximum_fraction_digits(1);
        formatter.set_rounding_mode(RoundingMode::HalfUp);
        assert_eq!(format(&formatter, Number::Float(0.1234)), "12.3%");
    }

    /// Currency style: symbol prefix, two fraction digits, negative values use
    /// the locale minus sign, and a custom negative prefix wins.
    ///
    /// `-12.345` is the tie case at two fraction digits: half-even (the
    /// default rounding mode) keeps the even kept digit, so 12.34|5 -> 12.34,
    /// not 12.35.
    #[test]
    fn currency_and_sign_affixes() {
        let formatter = styled(Style::Currency);
        assert_eq!(format(&formatter, Number::Float(1234.5)), "$1,234.50");
        assert_eq!(format(&formatter, Number::Float(-12.345)), "-$12.34");
        let mut formatter = styled(Style::Currency);
        formatter.set_negative_prefix("(");
        formatter.set_negative_suffix(")");
        assert_eq!(format(&formatter, Number::Float(-12.345)), "($12.34)");
        let mut locale = LocaleSymbols::default();
        locale.currency_symbol = "€".into();
        locale.decimal_separator = ",".into();
        let mut formatter = styled(Style::Currency);
        formatter.set_locale(locale);
        assert_eq!(format(&formatter, Number::Float(1234.5)), "€1,234,50");
    }

    /// Scientific style: mantissa plus `E<exponent>`, small and large values.
    #[test]
    fn scientific_style_family() {
        let formatter = styled(Style::Scientific);
        assert_eq!(format(&formatter, Number::Float(1234.5678)), "1.2345678E3");
        assert_eq!(format(&formatter, Number::Float(0.000123)), "1.23E-4");
        assert_eq!(format(&formatter, Number::Int(1)), "1E0");
        assert_eq!(format(&formatter, Number::Float(-2.5)), "-2.5E0");
    }

    /// `alwaysShowsDecimalSeparator` keeps the separator for whole numbers.
    #[test]
    fn always_shows_decimal_separator() {
        let mut formatter = styled(Style::None);
        assert_eq!(format(&formatter, Number::Int(5)), "5");
        formatter.set_always_shows_decimal_separator(true);
        assert_eq!(format(&formatter, Number::Int(5)), "5.");
    }

    /// Parsing: plain, grouped, signed, currency, percent and locale-decimal
    /// text all round-trip; junk fails instead of guessing.
    #[test]
    fn parsing_family() {
        let formatter = styled(Style::Decimal);
        assert_eq!(
            formatter.number_from_string("1234.5"),
            Some(Number::Float(1234.5))
        );
        assert_eq!(
            formatter.number_from_string("1,234"),
            Some(Number::Int(1234))
        );
        assert_eq!(formatter.number_from_string("-42"), Some(Number::Int(-42)));
        assert_eq!(formatter.number_from_string("+7"), Some(Number::Int(7)));
        let percent = styled(Style::Percent);
        assert_eq!(percent.number_from_string("12%"), Some(Number::Float(0.12)));
        let currency = styled(Style::Currency);
        assert_eq!(
            currency.number_from_string("$1,234.50"),
            Some(Number::Float(1234.5))
        );
        let mut french = styled(Style::Decimal);
        let mut locale = LocaleSymbols::default();
        locale.decimal_separator = ",".into();
        locale.grouping_separator = " ".into();
        french.set_locale(locale);
        assert_eq!(
            french.number_from_string("1 234,5"),
            Some(Number::Float(1234.5))
        );
        assert_eq!(formatter.number_from_string(""), None);
        assert_eq!(formatter.number_from_string("abc"), None);
        assert_eq!(formatter.number_from_string("1.2.3"), None);
    }

    /// Unsupported styles report a ranked missing-API line and do not fabricate
    /// formatted output for a style the guest asked for.
    #[test]
    fn unsupported_styles_are_ranked_not_invented() {
        assert_eq!(missing_rank("spellOut style"), Some(1));
        assert_eq!(missing_rank("ordinal style"), Some(2));
        assert_eq!(missing_rank("format pattern affixes"), Some(6));
        assert_eq!(missing_rank("not a feature"), None);
        assert_eq!(style_from_guest(5), Style::None);
        assert_eq!(style_from_guest(7), Style::Currency);
        assert_eq!(style_from_guest(1), Style::Decimal);
    }

    /// Values that cannot be written as a finite decimal are refused rather
    /// than formatted as a wrong number.
    #[test]
    fn non_finite_values_are_refused() {
        let formatter = styled(Style::Decimal);
        assert_eq!(formatter.string_from_number(Number::Float(f64::NAN)), None);
        assert_eq!(
            formatter.string_from_number(Number::Float(f64::INFINITY)),
            None
        );
    }

    /// Negative zero prints without a sign, as Foundation does.
    #[test]
    fn negative_zero_has_no_sign() {
        let formatter = styled(Style::Decimal);
        assert_eq!(format(&formatter, Number::Float(-0.0)), "0");
    }

    /// Round-trip property: formatting then parsing returns the same value for
    /// values the formatter can represent exactly at its fraction limit.
    #[test]
    fn format_parse_round_trip() {
        let formatter = styled(Style::Currency);
        for value in [0.0, 1.0, -1.0, 1234.5, -999.99, 0.01] {
            let text = format(&formatter, Number::Float(value));
            let parsed = formatter.number_from_string(&text);
            assert_eq!(parsed, Some(Number::Float(value)), "round trip {text}");
        }
    }
}

use super::{FrameworkState, GuestMemory, StubOutcome};
use wineglass_runtime::stubs::StubArgs;

pub(super) fn instance_message(
    g: &mut FrameworkState,
    receiver: u64,
    sel: &str,
    a: &StubArgs,
    _mem: &GuestMemory,
) -> Option<StubOutcome> {
    if g.objc.object_class(receiver) != Some("NSNumberFormatter") {
        return None;
    }
    if sel == "init" {
        g.number_formatters.insert(receiver, NumberFormatter::new());
        return Some(StubOutcome::Return(receiver));
    }
    let mut fmt = g
        .number_formatters
        .get(&receiver)
        .cloned()
        .unwrap_or_else(NumberFormatter::new);
    let outcome = match sel {
        "setNumberStyle:" => {
            fmt.set_style(Style::from_raw(a.args[2] as i64));
            Some(StubOutcome::Return(0))
        }
        "numberStyle" => Some(StubOutcome::Return(fmt.style().as_raw() as u64)),
        "setMinimumIntegerDigits:" => {
            fmt.set_minimum_integer_digits(a.args[2] as i64);
            Some(StubOutcome::Return(0))
        }
        "minimumIntegerDigits" => Some(StubOutcome::Return(fmt.minimum_integer_digits() as u64)),
        "setMaximumIntegerDigits:" => {
            fmt.set_maximum_integer_digits(a.args[2] as i64);
            Some(StubOutcome::Return(0))
        }
        "maximumIntegerDigits" => Some(StubOutcome::Return(fmt.maximum_integer_digits() as u64)),
        "setMinimumFractionDigits:" => {
            fmt.set_minimum_fraction_digits(a.args[2] as i64);
            Some(StubOutcome::Return(0))
        }
        "minimumFractionDigits" => Some(StubOutcome::Return(fmt.minimum_fraction_digits() as u64)),
        "setMaximumFractionDigits:" => {
            fmt.set_maximum_fraction_digits(a.args[2] as i64);
            Some(StubOutcome::Return(0))
        }
        "maximumFractionDigits" => Some(StubOutcome::Return(fmt.maximum_fraction_digits() as u64)),
        "setUsesGroupingSeparator:" => {
            fmt.set_uses_grouping_separator(a.args[2] != 0);
            Some(StubOutcome::Return(0))
        }
        "usesGroupingSeparator" => Some(StubOutcome::Return(u64::from(
            fmt.uses_grouping_separator(),
        ))),
        "setGroupingSize:" => {
            fmt.set_grouping_size(a.args[2] as i64);
            Some(StubOutcome::Return(0))
        }
        "groupingSize" => Some(StubOutcome::Return(fmt.grouping_size() as u64)),
        "setSecondaryGroupingSize:" => {
            fmt.set_secondary_grouping_size(a.args[2] as i64);
            Some(StubOutcome::Return(0))
        }
        "secondaryGroupingSize" => Some(StubOutcome::Return(fmt.secondary_grouping_size() as u64)),
        "setUsesSignificantDigits:" => {
            fmt.set_uses_significant_digits(a.args[2] != 0);
            Some(StubOutcome::Return(0))
        }
        "usesSignificantDigits" => Some(StubOutcome::Return(u64::from(
            fmt.uses_significant_digits(),
        ))),
        "setMinimumSignificantDigits:" => {
            fmt.set_minimum_significant_digits(a.args[2] as i64);
            Some(StubOutcome::Return(0))
        }
        "minimumSignificantDigits" => {
            Some(StubOutcome::Return(fmt.minimum_significant_digits() as u64))
        }
        "setMaximumSignificantDigits:" => {
            fmt.set_maximum_significant_digits(a.args[2] as i64);
            Some(StubOutcome::Return(0))
        }
        "maximumSignificantDigits" => {
            Some(StubOutcome::Return(fmt.maximum_significant_digits() as u64))
        }
        "setAlwaysShowsDecimalSeparator:" => {
            fmt.set_always_shows_decimal_separator(a.args[2] != 0);
            Some(StubOutcome::Return(0))
        }
        "alwaysShowsDecimalSeparator" => Some(StubOutcome::Return(u64::from(
            fmt.always_shows_decimal_separator(),
        ))),
        "setRoundingMode:" => {
            fmt.set_rounding_mode(RoundingMode::from_raw(a.args[2] as i64));
            Some(StubOutcome::Return(0))
        }
        "roundingMode" => Some(StubOutcome::Return(fmt.rounding_mode().as_raw() as u64)),
        "setPositivePrefix:" => {
            let v = g
                .get_string(a.args[2])
                .map(ToOwned::to_owned)
                .unwrap_or_default();
            fmt.set_positive_prefix(v);
            Some(StubOutcome::Return(0))
        }
        "positivePrefix" => {
            let text = fmt.positive_prefix();
            Some(StubOutcome::Return(g.ns_string(text)))
        }
        "setPositiveSuffix:" => {
            let v = g
                .get_string(a.args[2])
                .map(ToOwned::to_owned)
                .unwrap_or_default();
            fmt.set_positive_suffix(v);
            Some(StubOutcome::Return(0))
        }
        "positiveSuffix" => {
            let text = fmt.positive_suffix();
            Some(StubOutcome::Return(g.ns_string(text)))
        }
        "setNegativePrefix:" => {
            let v = g
                .get_string(a.args[2])
                .map(ToOwned::to_owned)
                .unwrap_or_default();
            fmt.set_negative_prefix(v);
            Some(StubOutcome::Return(0))
        }
        "negativePrefix" => {
            let text = fmt.negative_prefix();
            Some(StubOutcome::Return(g.ns_string(text)))
        }
        "setNegativeSuffix:" => {
            let v = g
                .get_string(a.args[2])
                .map(ToOwned::to_owned)
                .unwrap_or_default();
            fmt.set_negative_suffix(v);
            Some(StubOutcome::Return(0))
        }
        "negativeSuffix" => {
            let text = fmt.negative_suffix();
            Some(StubOutcome::Return(g.ns_string(text)))
        }
        "stringFromNumber:" => {
            let text = g
                .decimals
                .get(&a.args[2])
                .and_then(|s| s.parse::<f64>().ok());
            Some(StubOutcome::Return(
                match text.and_then(|v| fmt.string_from_number(Number::Float(v))) {
                    Some(text) => g.ns_string(text),
                    None => 0,
                },
            ))
        }
        "numberFromString:" => {
            let input = g
                .get_string(a.args[2])
                .map(ToOwned::to_owned)
                .unwrap_or_default();
            Some(StubOutcome::Return(match fmt.number_from_string(&input) {
                Some(Number::Int(v)) => {
                    let id = g.objc.alloc_object("NSNumber");
                    g.decimals.insert(id, v.to_string());
                    id
                }
                Some(Number::UInt(v)) => {
                    let id = g.objc.alloc_object("NSNumber");
                    g.decimals.insert(id, v.to_string());
                    id
                }
                Some(Number::Float(v)) => {
                    let id = g.objc.alloc_object("NSNumber");
                    g.decimals.insert(id, v.to_string());
                    id
                }
                None => 0,
            }))
        }
        _ => None,
    };
    if outcome.is_some() {
        g.number_formatters.insert(receiver, fmt);
    }
    outcome
}
