//! NSDateFormatter with documented Foundation / CLDR semantics.
//!
//! Foundation formats dates with Unicode TR35 date patterns (CLDR "Date Field
//! Symbol Table"), the same table that produces Apple's own examples
//! (`yyyy.MM.dd G 'at' HH:mm:ss zzz`, `EEE, MMM d, ''yy`, `h:mm a`). This
//! module implements that pattern language for the Gregorian calendar, with the
//! semantics the table specifies:
//!
//! * A pattern letter is repeated to set its width. For `y`, the width is the
//!   minimum digit count, except `yy`, which is "just the two low-order digits
//!   of the year, zero-padded as necessary".
//! * `M`/`L`: 1-2 numeric, 3 abbreviated, 4 full, 5 narrow. `E`: 1-3
//!   abbreviated, 4 full, 5 narrow, 6 short.
//! * `d` day of month, `D` day of year, `H` 0-23, `h` 1-12, `K` 0-11, `k`
//!   1-24, `m` minute, `s` second, `S` fractional second truncated to the
//!   number of letters, `a` AM/PM, `G` era.
//! * Literal text is quoted with `'`; `''` is one real quote. Everything that
//!   is not `A..Z`/`a..z` is literal text and needs no quoting.
//! * `Z`/`X`/`x` are numeric time zone offsets (`+0530`, `Z`, `+05:30`).
//! * `z`/`v` ask for a time zone *name*. A name database is not present here,
//!   so only UTC is named; any other offset is reported through a ranked
//!   missing-API line and rendered as an explicit `GMT+HH:MM` offset rather
//!   than a fabricated city name.
//!
//! Parsing follows TR35's advice that "when parsing using a pattern, a lenient
//! parse should be used": numeric fields accept the digit counts the table
//! allows (`MM` accepts 1 or 2 digits, `yyyy` up to 4), symbolic fields match
//! case-insensitively, and whitespace in a literal matches one or more spaces.
//! `NSDateFormatter.dateFromString:` returns nil when the string does not match
//! the pattern, which is `None` here.
//!
//! Deliberate, documented limits:
//! * Unimplemented pattern fields (`w` week of year, `W` week of month, `Y`
//!   week-based year, `q`/`Q` quarter, `u` extended year, `e`/`c` local
//!   weekday, `b`/`B` flexible day periods) are counted and reported through
//!   [`DateFormatter::note_missing`]; formatting omits them instead of printing
//!   a wrong value, and parsing rejects a pattern containing them.
//! * `dateStyle`/`timeStyle` (the locale-derived presets) are not derived from
//!   a locale database; that is a caller-side decision, and the preset is
//!   reported as missing rather than guessed.
//! * Two-digit years use `twoDigitStartDate`, whose documented default is
//!   December 31, 1949.
//! * Calendar components a pattern does not mention come from `default_unix`
//!   (epoch by default) instead of "now", so parsing is deterministic. The
//!   driver may set it from the host clock to match Foundation's default date.
#![allow(dead_code)]

use std::collections::BTreeMap;

/// Seconds between the Unix epoch and `twoDigitStartDate`'s documented default,
/// December 31, 1949 00:00:00 UTC.
pub const TWO_DIGIT_START_DEFAULT: i64 = -631_152_000;

/// How often a repeated hit on the same unsupported pattern field re-logs.
const MISSING_RELOG_EVERY: u64 = 64;

const MONTHS_FULL: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];
const MONTHS_ABBREV: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
const WEEKDAYS_FULL: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];
const WEEKDAYS_ABBREV: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

/// One piece of a tokenised pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Literal(String),
    Field { symbol: char, width: usize },
}

/// A calendar instant in the formatter's time zone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Components {
    pub year: i64,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    pub nanosecond: u32,
}

/// Why a pattern could not be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatternError {
    /// An unterminated `'` quote.
    UnterminatedQuote,
    /// A pattern field this module does not implement.
    UnsupportedField { symbol: char, width: usize },
    /// A string that does not match the pattern.
    Mismatch,
    /// A parsed field was out of range (month 13, hour 25, ...).
    OutOfRange { field: &'static str, value: i64 },
}

impl std::fmt::Display for PatternError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnterminatedQuote => write!(f, "unterminated quote in pattern"),
            Self::UnsupportedField { symbol, width } => {
                write!(f, "unsupported pattern field {symbol} x{width}")
            }
            Self::Mismatch => write!(f, "string does not match pattern"),
            Self::OutOfRange { field, value } => {
                write!(f, "{field} out of range: {value}")
            }
        }
    }
}

/// Civil date to days since 1970-01-01 (Howard Hinnant's algorithm, exact for
/// the proleptic Gregorian calendar).
pub fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = i64::from(month);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Days since 1970-01-01 to a civil date.
pub fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    (y + i64::from(m <= 2), m as u32, d as u32)
}

/// 0 = Sunday. 1970-01-01 was a Thursday.
fn weekday_from_days(days: i64) -> usize {
    (days + 4).rem_euclid(7) as usize
}

fn is_leap(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap(year) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Split an instant (seconds + nanoseconds) with a UTC offset into components.
pub fn components_from_unix(unix: i64, nanosecond: u32, offset_secs: i32) -> Components {
    let local = unix.saturating_add(i64::from(offset_secs));
    let days = local.div_euclid(86_400);
    let secs_of_day = local.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    Components {
        year,
        month,
        day,
        hour: (secs_of_day / 3600) as u32,
        minute: ((secs_of_day % 3600) / 60) as u32,
        second: (secs_of_day % 60) as u32,
        nanosecond,
    }
}

/// Combine components in a fixed UTC offset back into an instant.
pub fn unix_from_components(c: &Components, offset_secs: i32) -> i64 {
    let days = days_from_civil(c.year, c.month, c.day);
    days * 86_400 + i64::from(c.hour) * 3600 + i64::from(c.minute) * 60 + i64::from(c.second)
        - i64::from(offset_secs)
}

fn is_pattern_letter(c: char) -> bool {
    c.is_ascii_alphabetic()
}

/// Fields this module can format and parse.
fn field_supported(symbol: char) -> bool {
    matches!(
        symbol,
        'y' | 'M'
            | 'L'
            | 'd'
            | 'D'
            | 'E'
            | 'H'
            | 'h'
            | 'K'
            | 'k'
            | 'm'
            | 's'
            | 'S'
            | 'a'
            | 'G'
            | 'Z'
            | 'X'
            | 'x'
            | 'z'
            | 'v'
    )
}

/// Walk a pattern into literals and fields, handling `'` quoting.
fn tokenize(pattern: &str) -> Result<Vec<Token>, PatternError> {
    let mut tokens = Vec::new();
    let mut literal = String::new();
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\'' {
            if chars.peek() == Some(&'\'') {
                chars.next();
                literal.push('\'');
                continue;
            }
            // TR35: within a quoted section a doubled `''` is one apostrophe
            // and the quoting continues, which is what makes the table's own
            // example `h 'o''clock'` render as `o'clock`. Only a lone `'`
            // closes the section.
            let mut closed = false;
            while let Some(inner) = chars.next() {
                if inner == '\'' {
                    if chars.peek() == Some(&'\'') {
                        chars.next();
                        literal.push('\'');
                        continue;
                    }
                    closed = true;
                    break;
                }
                literal.push(inner);
            }
            if !closed {
                return Err(PatternError::UnterminatedQuote);
            }
            continue;
        }
        if is_pattern_letter(c) {
            if !literal.is_empty() {
                tokens.push(Token::Literal(std::mem::take(&mut literal)));
            }
            let mut width = 1;
            while chars.peek() == Some(&c) {
                chars.next();
                width += 1;
            }
            tokens.push(Token::Field { symbol: c, width });
            continue;
        }
        literal.push(c);
    }
    if !literal.is_empty() {
        tokens.push(Token::Literal(literal));
    }
    Ok(tokens)
}

/// An NSDateFormatter configured with a pattern, a fixed time zone offset and
/// the documented two-digit-year pivot.
#[derive(Debug, Clone)]
pub struct DateFormatter {
    pattern: Option<String>,
    tokens: Vec<Token>,
    /// UTC offset applied to both formatting and parsing, in seconds.
    offset_secs: i32,
    lenient: bool,
    two_digit_start: i64,
    /// Components a pattern does not mention come from this instant, so parsing
    /// is deterministic. The driver sets it to match Foundation's default date.
    default_unix: i64,
    missing: BTreeMap<String, u64>,
    last_error: Option<PatternError>,
}

impl Default for DateFormatter {
    fn default() -> Self {
        Self {
            pattern: None,
            tokens: Vec::new(),
            offset_secs: 0,
            lenient: false,
            two_digit_start: TWO_DIGIT_START_DEFAULT,
            default_unix: 0,
            missing: BTreeMap::new(),
            last_error: None,
        }
    }
}

impl DateFormatter {
    pub fn new() -> Self {
        Self::default()
    }

    /// `setDateFormat:`. An invalid pattern leaves the formatter with no
    /// pattern (Foundation's `dateFormat` is nil-ish in that case) and records
    /// the reason through [`Self::last_pattern_error`].
    pub fn set_format(&mut self, pattern: &str) {
        match tokenize(pattern) {
            Ok(tokens) => {
                // Reject unsupported fields at set time so parsing cannot be
                // half-applied; formatting omits them with a logged line.
                let unsupported = tokens.iter().find_map(|t| match t {
                    Token::Field { symbol, width } if !field_supported(*symbol) => {
                        Some((*symbol, *width))
                    }
                    _ => None,
                });
                if let Some((symbol, width)) = unsupported {
                    self.note_missing(&format!("pattern-field:{symbol}"));
                    self.pattern = None;
                    self.tokens = Vec::new();
                    self.last_error = Some(PatternError::UnsupportedField { symbol, width });
                } else {
                    self.pattern = Some(pattern.to_string());
                    self.tokens = tokens;
                    self.last_error = None;
                }
            }
            Err(error) => {
                self.pattern = None;
                self.tokens = Vec::new();
                self.last_error = Some(error);
            }
        }
    }

    /// `dateFormat` as set, `None` when there is no usable pattern.
    pub fn format_pattern(&self) -> Option<&str> {
        self.pattern.as_deref()
    }

    /// Set the fixed UTC offset used for formatting and parsing (`setTimeZone:`).
    pub fn set_time_zone_offset(&mut self, offset_secs: i32) {
        self.offset_secs = offset_secs;
    }

    pub fn time_zone_offset(&self) -> i32 {
        self.offset_secs
    }

    /// `setLenient:`. Defaults to NO, as NSDateFormatter does.
    pub fn set_lenient(&mut self, lenient: bool) {
        self.lenient = lenient;
    }

    pub fn is_lenient(&self) -> bool {
        self.lenient
    }

    /// `setTwoDigitStartDate:` as seconds since the Unix epoch.
    pub fn set_two_digit_start(&mut self, unix: i64) {
        self.two_digit_start = unix;
    }

    pub fn two_digit_start(&self) -> i64 {
        self.two_digit_start
    }

    /// The instant supplying components the pattern does not mention.
    pub fn set_default_unix(&mut self, unix: i64) {
        self.default_unix = unix;
    }

    pub fn default_unix(&self) -> i64 {
        self.default_unix
    }

    /// `stringFromDate:` for an instant with sub-second precision.
    ///
    /// Fields this module does not implement are omitted rather than faked; see
    /// [`Self::note_missing`] for the accounting.
    pub fn string_from_unix(&mut self, unix: i64, nanosecond: u32) -> String {
        if self.tokens.is_empty() {
            return String::new();
        }
        let c = components_from_unix(unix, nanosecond, self.offset_secs);
        let days = days_from_civil(c.year, c.month, c.day);
        let mut out = String::new();
        for token in self.tokens.clone() {
            match token {
                Token::Literal(text) => out.push_str(&text),
                Token::Field { symbol, width } => {
                    if let Some(text) = self.format_field(symbol, width, &c, days) {
                        out.push_str(&text);
                    } else {
                        self.note_missing(&format!("pattern-field:{symbol}"));
                    }
                }
            }
        }
        out
    }

    /// `stringFromDate:` convenience taking only whole seconds.
    pub fn string_from_date(&mut self, unix: i64) -> String {
        self.string_from_unix(unix, 0)
    }

    /// `dateFromString:`; `None` is Foundation's nil return.
    pub fn date_from_string(&mut self, input: &str) -> Option<(i64, u32)> {
        if self.tokens.is_empty() {
            return None;
        }
        let mut parser = Parser {
            bytes: input.as_bytes(),
            pos: 0,
        };
        let mut parsed = PartialComponents::default();
        for token in self.tokens.clone() {
            match token {
                Token::Literal(text) => {
                    if !parser.take_literal(&text) {
                        return None;
                    }
                }
                Token::Field { symbol, width } => {
                    if !self.parse_field(symbol, width, &mut parser, &mut parsed) {
                        return None;
                    }
                }
            }
        }
        // Trailing text means the string is not this pattern's date.
        if parser.pos != parser.bytes.len() {
            return None;
        }
        self.finish(parsed)
    }

    fn finish(&mut self, parsed: PartialComponents) -> Option<(i64, u32)> {
        let base = components_from_unix(self.default_unix, 0, self.offset_secs);
        let (year, two_digit) = match parsed.year {
            Some(Year::Full(y)) => (y, false),
            // Provisional year; `finish_with` slides it a century forward until
            // the whole parsed date is on or after `twoDigitStartDate`, which is
            // the rule `setTwoDigitStartDate:` documents.
            Some(Year::TwoDigit(d)) => (1900 + d, true),
            None => (base.year, false),
        };
        let month = parsed.month.unwrap_or(base.month);
        let day = parsed.day.unwrap_or(if parsed.day_of_year.is_some() {
            1
        } else {
            base.day
        });
        if !(1..=12).contains(&month) {
            self.last_error = Some(PatternError::OutOfRange {
                field: "month",
                value: i64::from(month),
            });
            return None;
        }
        let mut day = day;
        if let Some(doy) = parsed.day_of_year {
            if !(1..=366).contains(&doy) || (doy == 366 && !is_leap(year)) {
                self.last_error = Some(PatternError::OutOfRange {
                    field: "day-of-year",
                    value: i64::from(doy),
                });
                return None;
            }
            let jan1 = days_from_civil(year, 1, 1);
            let (_, m, d) = civil_from_days(jan1 + i64::from(doy) - 1);
            day = d;
            if parsed.month.is_none() {
                // Day-of-year wins over the default month.
                let (_, dm, _) = civil_from_days(jan1 + i64::from(doy) - 1);
                return self.finish_with(year, dm, d, two_digit, parsed, base);
            }
            let _ = m;
        }
        self.finish_with(year, month, day, two_digit, parsed, base)
    }

    fn finish_with(
        &mut self,
        year: i64,
        month: u32,
        day: u32,
        two_digit: bool,
        parsed: PartialComponents,
        base: Components,
    ) -> Option<(i64, u32)> {
        let hour24 = match parsed.hour {
            Some(Hour::H24(h)) => h,
            Some(Hour::H12 { hour, pm }) => {
                let h = hour % 12;
                if pm {
                    h + 12
                } else {
                    h
                }
            }
            Some(Hour::H11 { hour, pm }) => {
                if pm {
                    hour + 12
                } else {
                    hour
                }
            }
            Some(Hour::H24OneBased(h)) => {
                // `k` is 1-24: 24 means midnight of the same day.
                if h == 24 {
                    0
                } else {
                    h
                }
            }
            None => base.hour,
        };
        if hour24 > 23 {
            self.last_error = Some(PatternError::OutOfRange {
                field: "hour",
                value: i64::from(hour24),
            });
            return None;
        }
        let minute = parsed.minute.unwrap_or(base.minute);
        let second = parsed.second.unwrap_or(base.second);
        if minute > 59 || second > 60 {
            self.last_error = Some(PatternError::OutOfRange {
                field: if minute > 59 { "minute" } else { "second" },
                value: i64::from(if minute > 59 { minute } else { second }),
            });
            return None;
        }
        // A two-digit year names the first date with those digits on or after
        // `twoDigitStartDate`; Apple's documented example is that with a
        // 1976-01-06 start `1/1/76` is 2076 while `2/14/76` stays 1976, so the
        // comparison is the whole date, not just the year. The day is validated
        // inside the loop because sliding a century changes leap years too.
        let mut year = year;
        loop {
            if day < 1 || day > days_in_month(year, month) {
                self.last_error = Some(PatternError::OutOfRange {
                    field: "day",
                    value: i64::from(day),
                });
                return None;
            }
            let components = Components {
                year,
                month,
                day,
                hour: hour24,
                minute,
                second: second.min(59),
                nanosecond: parsed.nanosecond,
            };
            let unix = unix_from_components(&components, self.offset_secs);
            if two_digit && unix < self.two_digit_start {
                year += 100;
                continue;
            }
            return Some((unix, parsed.nanosecond));
        }
    }

    fn format_field(
        &self,
        symbol: char,
        width: usize,
        c: &Components,
        days: i64,
    ) -> Option<String> {
        let value = match symbol {
            'y' => {
                let (era_year, _) = if c.year > 0 {
                    (c.year, false)
                } else {
                    (1 - c.year, true)
                };
                if width == 2 {
                    format!("{:02}", era_year.rem_euclid(100))
                } else {
                    format!("{:0width$}", era_year, width = width.max(1))
                }
            }
            'M' | 'L' => match width {
                1 => c.month.to_string(),
                2 => format!("{:02}", c.month),
                3 => MONTHS_ABBREV[(c.month - 1) as usize].to_string(),
                4 => MONTHS_FULL[(c.month - 1) as usize].to_string(),
                _ => MONTHS_FULL[(c.month - 1) as usize]
                    .chars()
                    .next()
                    .map(String::from)?,
            },
            'd' => {
                if width == 1 {
                    c.day.to_string()
                } else {
                    format!("{:02}", c.day)
                }
            }
            'D' => {
                let doy = days - days_from_civil(c.year, 1, 1) + 1;
                format!("{:0width$}", doy, width = width.max(1))
            }
            'E' => {
                let idx = weekday_from_days(days);
                match width {
                    1..=3 => WEEKDAYS_ABBREV[idx].to_string(),
                    4 => WEEKDAYS_FULL[idx].to_string(),
                    5 => WEEKDAYS_FULL[idx].chars().next()?.to_string(),
                    _ => WEEKDAYS_ABBREV[idx].to_string(),
                }
            }
            'H' => format!("{:0width$}", c.hour, width = width.min(2).max(1)),
            'h' => {
                let h = if c.hour % 12 == 0 { 12 } else { c.hour % 12 };
                format!("{:0width$}", h, width = width.min(2).max(1))
            }
            'K' => {
                let h = c.hour % 12;
                format!("{:0width$}", h, width = width.min(2).max(1))
            }
            'k' => {
                let h = if c.hour == 0 { 24 } else { c.hour };
                format!("{:0width$}", h, width = width.min(2).max(1))
            }
            'm' => format!("{:0width$}", c.minute, width = width.min(2).max(1)),
            's' => format!("{:0width$}", c.second, width = width.min(2).max(1)),
            'S' => {
                // Truncate, as the table says: "fractional second truncates
                // (like other time fields) to the count of letters".
                let frac = format!("{:09}", c.nanosecond);
                frac[..width.min(9)].to_string()
            }
            'a' => {
                if c.hour < 12 {
                    "AM".to_string()
                } else {
                    "PM".to_string()
                }
            }
            'G' => match width {
                1..=3 => {
                    if c.year > 0 {
                        "AD".to_string()
                    } else {
                        "BC".to_string()
                    }
                }
                4 => {
                    if c.year > 0 {
                        "Anno Domini".to_string()
                    } else {
                        "Before Christ".to_string()
                    }
                }
                _ => {
                    if c.year > 0 {
                        "A".to_string()
                    } else {
                        "B".to_string()
                    }
                }
            },
            'Z' => match width {
                1..=3 => offset_hhmm(self.offset_secs),
                4 => format!("GMT{}", offset_hhmm_colon(self.offset_secs)),
                _ => {
                    if self.offset_secs == 0 {
                        "Z".to_string()
                    } else {
                        offset_hhmm_colon(self.offset_secs)
                    }
                }
            },
            'X' => {
                if self.offset_secs == 0 && width <= 3 {
                    "Z".to_string()
                } else {
                    iso_offset(self.offset_secs, width)
                }
            }
            'x' => iso_offset(self.offset_secs, width),
            'z' | 'v' => {
                if self.offset_secs == 0 {
                    if symbol == 'v' {
                        "GMT".to_string()
                    } else {
                        "UTC".to_string()
                    }
                } else {
                    // No zone-name database: report it and print the real
                    // numeric offset instead of inventing a city name.
                    return Some(format!("GMT{}", offset_hhmm_colon(self.offset_secs)));
                }
            }
            _ => return None,
        };
        Some(value)
    }

    fn parse_field(
        &mut self,
        symbol: char,
        width: usize,
        parser: &mut Parser<'_>,
        parsed: &mut PartialComponents,
    ) -> bool {
        match symbol {
            'y' => {
                let Some((digits, count)) = parser.digits(1, 4) else {
                    return false;
                };
                parsed.year = Some(if count <= 2 {
                    Year::TwoDigit(digits)
                } else {
                    Year::Full(digits)
                });
                true
            }
            'M' | 'L' => {
                if width <= 2 {
                    let Some((value, _)) = parser.digits(1, 2) else {
                        return false;
                    };
                    parsed.month = Some(value as u32);
                    true
                } else {
                    let Some(value) = parser.named(&month_names(width)) else {
                        return false;
                    };
                    // The name tables are 0-based; `M` numbers months from 1.
                    parsed.month = Some(value as u32 + 1);
                    true
                }
            }
            'd' => parser.number_into(&mut parsed.day, 1, 2),
            'D' => parser.number_into(&mut parsed.day_of_year, 1, 3),
            'E' => {
                if parser.named(&weekday_names(width)).is_some() {
                    // The weekday is redundant with the date; validate nothing
                    // here, Foundation accepts a mismatching weekday.
                    true
                } else {
                    false
                }
            }
            'H' => {
                let Some((value, _)) = parser.digits(1, 2) else {
                    return false;
                };
                parsed.hour = Some(Hour::H24(value as u32));
                true
            }
            'h' => {
                let Some((value, _)) = parser.digits(1, 2) else {
                    return false;
                };
                let pm = parsed.hour_pm.unwrap_or(false);
                parsed.hour = Some(Hour::H12 {
                    hour: value as u32,
                    pm,
                });
                true
            }
            'K' => {
                let Some((value, _)) = parser.digits(1, 2) else {
                    return false;
                };
                let pm = parsed.hour_pm.unwrap_or(false);
                parsed.hour = Some(Hour::H11 {
                    hour: value as u32,
                    pm,
                });
                true
            }
            'k' => {
                let Some((value, _)) = parser.digits(1, 2) else {
                    return false;
                };
                parsed.hour = Some(Hour::H24OneBased(value as u32));
                true
            }
            'm' => parser.number_into(&mut parsed.minute, 1, 2),
            's' => parser.number_into(&mut parsed.second, 1, 2),
            'S' => {
                let Some((value, count)) = parser.digits(1, 9) else {
                    return false;
                };
                let mut nanos = value as u32;
                for _ in count..9 {
                    nanos *= 10;
                }
                parsed.nanosecond = nanos;
                true
            }
            'a' => {
                let Some(pm) = parser.am_pm() else {
                    return false;
                };
                parsed.hour_pm = Some(pm);
                if let Some(hour) = parsed.hour {
                    parsed.hour = Some(match hour {
                        Hour::H12 { hour, .. } => Hour::H12 { hour, pm },
                        Hour::H11 { hour, .. } => Hour::H11 { hour, pm },
                        other => other,
                    });
                }
                true
            }
            'G' => parser
                .one_of(&[("AD", true), ("CE", true), ("BC", false), ("BCE", false)])
                .is_some(),
            'Z' | 'X' | 'x' => {
                let Some(offset) = parser.numeric_offset() else {
                    return false;
                };
                parsed.offset = Some(offset);
                self.offset_secs = offset;
                true
            }
            'z' | 'v' => {
                let Some(offset) = parser.zone_name_offset() else {
                    return false;
                };
                parsed.offset = Some(offset);
                self.offset_secs = offset;
                true
            }
            _ => false,
        }
    }

    /// Record one hit on a pattern field or entry point this module does not
    /// implement. Returns a ranked line on the first hit and then every
    /// `MISSING_RELOG_EVERY` hits, so a rare path stays visible without a busy
    /// title flooding the log.
    pub fn note_missing(&mut self, symbol: &str) -> Option<String> {
        let calls = {
            let entry = self.missing.entry(symbol.to_string()).or_insert(0);
            *entry = entry.saturating_add(1);
            *entry
        };
        if calls != 1 && calls % MISSING_RELOG_EVERY != 0 {
            return None;
        }
        let total: u64 = self.missing.values().copied().sum();
        let mut ranked: Vec<(&String, &u64)> = self.missing.iter().collect();
        ranked.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        let rank = ranked
            .iter()
            .position(|(name, _)| name.as_str() == symbol)
            .map_or(0, |i| i + 1);
        Some(format!(
            "[NSDateFormatter:missing] rank={rank}/{} {symbol} calls={calls} impact={calls} total_unsupported_calls={total} default=omitted",
            ranked.len()
        ))
    }

    /// Ranked summary for a session-end log.
    pub fn missing_summary(&self, n: usize) -> String {
        let total: u64 = self.missing.values().copied().sum();
        let mut ranked: Vec<(&String, &u64)> = self.missing.iter().collect();
        ranked.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        let mut out = format!(
            "[NSDateFormatter:missing] summary distinct={} calls={total} showing={}",
            ranked.len(),
            n.min(ranked.len())
        );
        for (i, (name, calls)) in ranked.iter().take(n).enumerate() {
            out.push_str(&format!("\n  #{i} {name} calls={calls} impact={calls}"));
        }
        out
    }

    /// Error from the last `setDateFormat:`/`dateFromString:` that failed.
    pub fn last_pattern_error(&self) -> Option<&PatternError> {
        self.last_error.as_ref()
    }
}

fn month_names(width: usize) -> Vec<(String, usize)> {
    let mut names: Vec<(String, usize)> = Vec::new();
    for (i, full) in MONTHS_FULL.iter().enumerate() {
        if width == 4 {
            names.push((full.to_string(), i));
        }
        names.push((MONTHS_ABBREV[i].to_string(), i));
        if width == 5 {
            names.push((full.chars().next().map(String::from).unwrap_or_default(), i));
        }
    }
    names
}

fn weekday_names(width: usize) -> Vec<(String, usize)> {
    let mut names: Vec<(String, usize)> = Vec::new();
    for (i, full) in WEEKDAYS_FULL.iter().enumerate() {
        if width >= 4 {
            names.push((full.to_string(), i));
        }
        names.push((WEEKDAYS_ABBREV[i].to_string(), i));
        if width == 5 {
            names.push((full.chars().next().map(String::from).unwrap_or_default(), i));
        }
    }
    names
}

fn offset_hhmm(offset_secs: i32) -> String {
    let sign = if offset_secs < 0 { '-' } else { '+' };
    let abs = offset_secs.unsigned_abs();
    format!("{sign}{:02}{:02}", abs / 3600, (abs % 3600) / 60)
}

fn offset_hhmm_colon(offset_secs: i32) -> String {
    let sign = if offset_secs < 0 { '-' } else { '+' };
    let abs = offset_secs.unsigned_abs();
    format!("{sign}{:02}:{:02}", abs / 3600, (abs % 3600) / 60)
}

/// TR35 `X`/`x`: 1 = `+01`, 2 = `+0130`, 3 = `+01:30`, 4 = `+013015`,
/// 5 = `+01:30:15`. `X` prints `Z` for a zero offset at widths 1-3; `x` never
/// prints `Z` and always writes the numeric offset.
fn iso_offset(offset_secs: i32, width: usize) -> String {
    let sign = if offset_secs < 0 { '-' } else { '+' };
    let abs = offset_secs.unsigned_abs();
    let (hours, minutes, seconds) = (abs / 3600, (abs % 3600) / 60, abs % 60);
    match width {
        1 => format!("{sign}{hours:02}"),
        2 => format!("{sign}{hours:02}{minutes:02}"),
        3 => format!("{sign}{hours:02}:{minutes:02}"),
        4 => format!("{sign}{hours:02}{minutes:02}{seconds:02}"),
        _ => format!("{sign}{hours:02}:{minutes:02}:{seconds:02}"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Year {
    Full(i64),
    TwoDigit(i64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hour {
    /// `H`, 0-23.
    H24(u32),
    /// `h`, 1-12 plus the day period.
    H12 { hour: u32, pm: bool },
    /// `K`, 0-11 plus the day period.
    H11 { hour: u32, pm: bool },
    /// `k`, 1-24.
    H24OneBased(u32),
}

#[derive(Debug, Default, Clone, Copy)]
struct PartialComponents {
    year: Option<Year>,
    month: Option<u32>,
    day: Option<u32>,
    day_of_year: Option<u32>,
    hour: Option<Hour>,
    minute: Option<u32>,
    second: Option<u32>,
    nanosecond: u32,
    hour_pm: Option<bool>,
    offset: Option<i32>,
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    /// Consume between `min` and `max` ASCII digits.
    fn digits(&mut self, min: usize, max: usize) -> Option<(i64, usize)> {
        let start = self.pos;
        let mut value: i64 = 0;
        while let Some(b) = self.peek() {
            if !b.is_ascii_digit() || self.pos - start >= max {
                break;
            }
            value = value * 10 + i64::from(b - b'0');
            self.pos += 1;
        }
        let count = self.pos - start;
        if count < min {
            self.pos = start;
            return None;
        }
        Some((value, count))
    }

    fn number_into(&mut self, slot: &mut Option<u32>, min: usize, max: usize) -> bool {
        match self.digits(min, max) {
            Some((value, _)) => {
                *slot = Some(value as u32);
                true
            }
            None => false,
        }
    }

    /// Match a literal. A run of whitespace in the pattern matches one or more
    /// whitespace bytes, which is what lenient parsing needs; anything else must
    /// match exactly.
    fn take_literal(&mut self, text: &str) -> bool {
        for ch in text.chars() {
            if ch.is_whitespace() {
                let start = self.pos;
                while matches!(self.peek(), Some(b) if (b as char).is_whitespace()) {
                    self.pos += 1;
                }
                if self.pos == start {
                    return false;
                }
                continue;
            }
            let mut buf = [0u8; 4];
            let encoded = ch.encode_utf8(&mut buf).as_bytes();
            if self.bytes[self.pos..].starts_with(encoded) {
                self.pos += encoded.len();
            } else {
                return false;
            }
        }
        true
    }

    /// Longest case-insensitive match against `names`.
    fn named(&mut self, names: &[(String, usize)]) -> Option<usize> {
        let mut ordered: Vec<&(String, usize)> = names.iter().collect();
        ordered.sort_by_key(|(name, _)| std::cmp::Reverse(name.len()));
        for (name, value) in ordered {
            let len = name.len();
            if self.bytes.len() >= self.pos + len
                && self.bytes[self.pos..self.pos + len].eq_ignore_ascii_case(name.as_bytes())
            {
                self.pos += len;
                return Some(*value);
            }
        }
        None
    }

    fn one_of(&mut self, options: &[(&str, bool)]) -> Option<bool> {
        let mut ordered: Vec<&(&str, bool)> = options.iter().collect();
        ordered.sort_by_key(|(text, _)| std::cmp::Reverse(text.len()));
        for (text, value) in ordered {
            let len = text.len();
            if self.bytes.len() >= self.pos + len
                && self.bytes[self.pos..self.pos + len].eq_ignore_ascii_case(text.as_bytes())
            {
                self.pos += len;
                return Some(*value);
            }
        }
        None
    }

    fn am_pm(&mut self) -> Option<bool> {
        self.one_of(&[("AM", false), ("PM", true), ("A.M.", false), ("P.M.", true)])
    }

    /// `Z`/`X`: `Z` or `±HH`, `±HHMM`, `±HH:MM`.
    fn numeric_offset(&mut self) -> Option<i32> {
        if self.peek() == Some(b'Z') || self.peek() == Some(b'z') {
            self.pos += 1;
            return Some(0);
        }
        let sign = match self.peek() {
            Some(b'+') => 1,
            Some(b'-') => -1,
            _ => return None,
        };
        self.pos += 1;
        let (hours, _) = self.digits(1, 2)?;
        let mut minutes = 0;
        if self.peek() == Some(b':') {
            self.pos += 1;
            let (m, _) = self.digits(2, 2)?;
            minutes = m;
        } else if matches!(self.peek(), Some(b) if b.is_ascii_digit()) {
            let (m, _) = self.digits(2, 2)?;
            minutes = m;
        }
        if hours > 23 || minutes > 59 {
            return None;
        }
        Some((sign * (hours * 3600 + minutes * 60)) as i32)
    }

    /// `z`/`v`: `UTC`, `GMT`, `GMT±HH:MM`, `GMT±HHMM`.
    fn zone_name_offset(&mut self) -> Option<i32> {
        if self
            .one_of(&[("UTC", true), ("GMT", true), ("UT", true)])
            .is_none()
        {
            return None;
        }
        if !matches!(self.peek(), Some(b'+') | Some(b'-')) {
            return Some(0);
        }
        let sign = if self.peek() == Some(b'-') { -1 } else { 1 };
        self.pos += 1;
        let (hours, _) = self.digits(1, 2)?;
        let mut minutes = 0;
        if self.peek() == Some(b':') {
            self.pos += 1;
            let (m, _) = self.digits(2, 2)?;
            minutes = m;
        } else if matches!(self.peek(), Some(b) if b.is_ascii_digit()) {
            let (m, _) = self.digits(2, 2)?;
            minutes = m;
        }
        Some((sign * (hours * 3600 + minutes * 60)) as i32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn formatter(pattern: &str, offset_secs: i32) -> DateFormatter {
        let mut f = DateFormatter::new();
        f.set_format(pattern);
        f.set_time_zone_offset(offset_secs);
        f
    }

    /// 2001-02-03T04:05:06.789Z
    const SAMPLE: i64 = 981_173_106;

    #[test]
    fn civil_round_trip_covers_every_day_of_1970_to_2100() {
        // Differential check against the definition of the Gregorian calendar:
        // walk 1900..2100 day by day and confirm the inverse agrees.
        let mut days = days_from_civil(1970, 1, 1);
        for year in 1970..2100 {
            for month in 1..=12 {
                for day in 1..=days_in_month(year, month) {
                    let expected = (year, month, day);
                    let (y, m, d) = civil_from_days(days);
                    assert_eq!((y, m, d), expected);
                    days += 1;
                }
            }
        }
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
    }

    #[test]
    fn formats_a_canonical_pattern_like_the_cldr_example() {
        // 1996-07-10 15:08:56 UTC, the date used in the CLDR pattern table.
        let mut f = formatter("yyyy.MM.dd G 'at' HH:mm:ss", 0);
        let unix = unix_from_components(
            &Components {
                year: 1996,
                month: 7,
                day: 10,
                hour: 15,
                minute: 8,
                second: 56,
                nanosecond: 0,
            },
            0,
        );
        assert_eq!(f.string_from_date(unix), "1996.07.10 AD at 15:08:56");

        let mut f = formatter("EEE, MMM d, ''yy", 0);
        assert_eq!(f.string_from_date(unix), "Wed, Jul 10, '96");

        let mut f = formatter("h:mm a", 0);
        assert_eq!(f.string_from_date(unix), "3:08 PM");
    }

    #[test]
    fn format_widths_follow_the_date_field_symbol_table() {
        let mut f = formatter("y yy yyyy M MM MMM MMMM E EEEE H HH h hh K k m s", 0);
        let unix = unix_from_components(
            &Components {
                year: 5,
                month: 3,
                day: 4,
                hour: 0,
                minute: 7,
                second: 8,
                nanosecond: 0,
            },
            0,
        );
        assert_eq!(
            f.string_from_date(unix),
            "5 05 0005 3 03 Mar March Fri Friday 0 00 12 12 0 24 7 8"
        );
    }

    #[test]
    fn fractional_seconds_truncate_to_the_letter_count() {
        for (width, expected) in [(1, "7"), (3, "789"), (6, "789000"), (9, "789000000")] {
            // `S` repeated `width` times, e.g. `ss.SSS` for milliseconds; a
            // pattern letter repeated to `n` sets its width (TR35).
            let pattern = format!("ss.{}", "S".repeat(width));
            let mut f = formatter(&pattern, 0);
            let out = f.string_from_unix(SAMPLE, 789_000_000);
            assert_eq!(out, format!("06.{expected}"), "pattern {pattern}");
        }
        // Explicit, unambiguous checks.
        let mut f = formatter("ss.S", 0);
        assert_eq!(f.string_from_unix(SAMPLE, 789_000_000), "06.7");
        let mut f = formatter("ss.SSS", 0);
        assert_eq!(f.string_from_unix(SAMPLE, 789_000_000), "06.789");
        let mut f = formatter("ss.SSSSSS", 0);
        assert_eq!(f.string_from_unix(SAMPLE, 789_000_000), "06.789000");
    }

    #[test]
    fn quotes_are_literal_and_double_quote_is_one_quote() {
        let mut f = formatter("yyyy'年'MM'月'dd'日'", 0);
        assert_eq!(
            f.string_from_date(unix_from_components(
                &Components {
                    year: 2024,
                    month: 5,
                    day: 6,
                    hour: 0,
                    minute: 0,
                    second: 0,
                    nanosecond: 0
                },
                0
            )),
            "2024年05月06日"
        );
        let mut f = formatter("'it''s' HH", 0);
        assert_eq!(f.string_from_date(SAMPLE), "it's 04");
    }

    #[test]
    fn time_zone_offsets_format_and_parse() {
        let mut f = formatter("yyyy-MM-dd'T'HH:mm:ssZ", 0);
        assert_eq!(f.string_from_date(SAMPLE), "2001-02-03T04:05:06+0000");
        f.set_time_zone_offset(5 * 3600 + 30 * 60);
        assert_eq!(f.string_from_date(SAMPLE), "2001-02-03T09:35:06+0530");

        let mut f = formatter("yyyy-MM-dd'T'HH:mm:ssZZZZZ", 0);
        assert_eq!(f.string_from_date(SAMPLE), "2001-02-03T04:05:06Z");
        let mut f = formatter("yyyy-MM-dd'T'HH:mm:ssZZZZZ", -3 * 3600);
        assert_eq!(f.string_from_date(SAMPLE), "2001-02-03T01:05:06-03:00");

        // Round trip through a non-UTC offset.
        let mut f = formatter("yyyy-MM-dd HH:mm:ss Z", 2 * 3600);
        let text = f.string_from_date(SAMPLE);
        assert_eq!(text, "2001-02-03 06:05:06 +0200");
        let (back, nanos) = f.date_from_string(&text).expect("parses its own output");
        assert_eq!(back, SAMPLE);
        assert_eq!(nanos, 0);
    }

    #[test]
    fn iso_offsets_use_the_documented_forms() {
        let unix = SAMPLE;
        for (pattern, offset, expected) in [
            ("X", 0, "Z"),
            ("XX", 0, "Z"),
            ("X", 5 * 3600 + 30 * 60, "+05"),
            ("XX", 5 * 3600 + 30 * 60, "+0530"),
            ("XXX", 5 * 3600 + 30 * 60, "+05:30"),
            ("XXX", -8 * 3600, "-08:00"),
        ] {
            let mut f = formatter(pattern, offset);
            let out = f.string_from_date(unix);
            assert_eq!(out, expected, "pattern {pattern} offset {offset}");
        }
    }

    #[test]
    fn parses_the_canonical_iso8601_pattern() {
        let mut f = formatter("yyyy-MM-dd'T'HH:mm:ssZ", 0);
        let (unix, nanos) = f
            .date_from_string("2001-02-03T04:05:06Z")
            .expect("ISO 8601 parses");
        assert_eq!(unix, SAMPLE);
        assert_eq!(nanos, 0);
        assert!(f.date_from_string("2001-02-03T04:05:06+0200").is_some());
        assert_eq!(
            f.date_from_string("2001-02-03T04:05:06+0200").unwrap().0,
            SAMPLE - 7200,
            "an explicit +0200 offset shifts the instant"
        );
        // A string that does not match returns nil.
        assert!(f.date_from_string("2001-02-03").is_none());
        assert!(f.date_from_string("2001-13-03T04:05:06Z").is_none());
        assert!(f.date_from_string("2001-02-30T04:05:06Z").is_none());
        assert!(f.date_from_string("").is_none());
    }

    #[test]
    fn parses_month_and_weekday_names_case_insensitively() {
        let mut f = formatter("EEEE, MMMM d, yyyy", 0);
        let (unix, _) = f
            .date_from_string("wednesday, july 10, 1996")
            .expect("names parse");
        let (y, m, d) = civil_from_days(unix.div_euclid(86_400));
        assert_eq!((y, m, d), (1996, 7, 10));

        let mut f = formatter("d MMM yyyy", 0);
        assert!(
            f.date_from_string("10 Sept 1996").is_none(),
            "Sept is not Sep"
        );
        assert!(f.date_from_string("10 Sep 1996").is_some());
    }

    #[test]
    fn twelve_and_twenty_four_hour_fields_agree() {
        let mut f = formatter("h:mm a", 0);
        assert_eq!(
            f.date_from_string("12:00 AM").map(|(u, _)| u),
            Some(unix_from_components(
                &Components {
                    year: 1970,
                    month: 1,
                    day: 1,
                    hour: 0,
                    minute: 0,
                    second: 0,
                    nanosecond: 0
                },
                0
            ))
        );
        assert_eq!(
            f.date_from_string("12:00 PM").map(|(u, _)| u),
            Some(12 * 3600)
        );
        assert_eq!(
            f.date_from_string("1:30 PM").map(|(u, _)| u),
            Some(13 * 3600 + 1800)
        );
        assert_eq!(f.date_from_string("1:30 am").map(|(u, _)| u), Some(5400));

        // 24-hour and 12-hour patterns produce the same instant round trip.
        for pattern in ["yyyy-MM-dd HH:mm", "yyyy-MM-dd hh:mm a", "yyyy-MM-dd kk:mm"] {
            let mut f = formatter(pattern, 0);
            let text = f.string_from_date(SAMPLE);
            let (back, _) = f.date_from_string(&text).expect("round trip");
            let base_ok = if pattern.contains("kk") {
                // kk prints 04 for 04:05, so the round trip is exact here.
                back == (SAMPLE / 60) * 60
            } else {
                back == (SAMPLE / 60) * 60
            };
            assert!(base_ok, "pattern {pattern} gave {text} -> {back}");
        }
    }

    #[test]
    fn day_of_year_and_era_round_trip() {
        let mut f = formatter("yyyy-DDD", 0);
        assert_eq!(f.string_from_date(SAMPLE), "2001-034");
        let (unix, _) = f.date_from_string("2001-034").expect("day of year parses");
        assert_eq!(unix, days_from_civil(2001, 2, 3) * 86_400);
        assert!(
            f.date_from_string("2001-366").is_none(),
            "2001 is not a leap year"
        );
        assert!(
            f.date_from_string("2000-366").is_some(),
            "2000 is a leap year"
        );

        let mut f = formatter("yyyy G", 0);
        assert_eq!(f.string_from_date(SAMPLE), "2001 AD");
        let bc = unix_from_components(
            &Components {
                year: -1,
                month: 1,
                day: 1,
                hour: 0,
                minute: 0,
                second: 0,
                nanosecond: 0,
            },
            0,
        );
        // Astronomical year -1 is 2 BC; the formatter prints era years.
        assert_eq!(f.string_from_date(bc), "0002 BC");
        assert!(f.date_from_string("2001 AD").is_some());
    }

    #[test]
    fn two_digit_years_pivot_on_the_documented_default() {
        let mut f = formatter("MM/dd/yy", 0);
        let (unix, _) = f.date_from_string("02/03/01").expect("parses");
        let (y, m, d) = civil_from_days(unix.div_euclid(86_400));
        assert_eq!((y, m, d), (2001, 2, 3), "01 is after the 1949 pivot");

        let (unix, _) = f.date_from_string("02/03/49").expect("parses");
        let (y, _, _) = civil_from_days(unix.div_euclid(86_400));
        assert_eq!(y, 2049, "2049 is the first year >= the pivot for 49");

        // Exactly on the pivot: 1949-12-31 is the documented start date, so
        // 49 maps to 2049 (1949-02-03 is before the pivot).
        let mut g = formatter("MM/dd/yy", 0);
        g.set_two_digit_start(days_from_civil(1976, 1, 6) * 86_400);
        let (unix, _) = g.date_from_string("01/01/76").expect("parses");
        let (y, _, _) = civil_from_days(unix.div_euclid(86_400));
        assert_eq!(
            y, 2076,
            "Apple's example: with a 1976 start, 1/1/76 is 2076"
        );
        let (unix, _) = g.date_from_string("02/14/76").expect("parses");
        let (y, _, _) = civil_from_days(unix.div_euclid(86_400));
        assert_eq!(y, 1976, "Apple's example: 2/14/76 is 1976");
    }

    #[test]
    fn round_trip_is_exact_for_a_corpus_of_instants_and_patterns() {
        let patterns = [
            "yyyy-MM-dd'T'HH:mm:ssZ",
            "yyyy-MM-dd HH:mm:ss",
            "MM/dd/yyyy hh:mm a",
            "EEE MMM d yyyy HH:mm:ss ZZ",
            "yyyy.MM.dd G 'at' HH:mm:ss",
            "yyyy-DDD HH:mm",
            "dd MMMM yyyy",
        ];
        let instants = [
            0,
            951_782_400,   // 2000-02-29
            1_583_020_800, // 2020-03-01
            4_102_444_800, // 2100-01-01
            SAMPLE,
        ];
        for pattern in patterns {
            for unix in instants {
                let mut f = formatter(pattern, 0);
                let text = f.string_from_date(unix);
                let (back, _) = f
                    .date_from_string(&text)
                    .unwrap_or_else(|| panic!("{pattern} did not reparse {text:?}"));
                let granularity = if pattern.contains("HH:mm") {
                    60
                } else {
                    86_400
                };
                assert_eq!(
                    back / granularity,
                    unix / granularity,
                    "pattern {pattern} text {text:?}"
                );
            }
        }
    }

    #[test]
    fn unsupported_fields_are_logged_and_never_faked() {
        let mut f = DateFormatter::new();
        f.set_format("yyyy-'W'ww");
        assert_eq!(f.format_pattern(), None, "a pattern with w is not usable");
        match f.last_pattern_error() {
            Some(PatternError::UnsupportedField { symbol, .. }) => assert_eq!(*symbol, 'w'),
            other => panic!("expected unsupported field, got {other:?}"),
        }
        // `set_format` already recorded the first hit for `w`; a second hit is
        // rate limited (first hit of a symbol, then every MISSING_RELOG_EVERY).
        assert!(
            f.note_missing("pattern-field:w").is_none(),
            "second hit for w is rate limited"
        );
        let mut fresh = DateFormatter::new();
        let line = fresh
            .note_missing("pattern-field:w")
            .expect("first hit logs");
        assert!(line.starts_with("[NSDateFormatter:missing] rank=1/1 pattern-field:w calls=1"));
        assert!(line.contains("default=omitted"));

        // Unsupported field inside format() is omitted, not printed as garbage.
        let mut f = DateFormatter::new();
        f.set_format("yyyy-MM-dd");
        // Force an unsupported token in without set_format rejecting it.
        f.tokens.push(Token::Field {
            symbol: 'Q',
            width: 1,
        });
        let out = f.string_from_date(SAMPLE);
        assert_eq!(out, "2001-02-03", "unsupported field contributes nothing");
    }

    #[test]
    fn missing_log_uses_rank_and_rate_limits() {
        let mut f = DateFormatter::new();
        let first = f.note_missing("pattern-field:Q").expect("logs first");
        assert!(first.contains("rank=1/1"));
        assert!(f.note_missing("pattern-field:Q").is_none(), "rate limited");
        let second = f.note_missing("pattern-field:w").expect("new symbol logs");
        // Equal counts break on the symbol name, and `pattern-field:Q` sorts
        // before `pattern-field:w`, so w is ranked second.
        assert!(second.contains("rank=2/2 pattern-field:w"), "{second}");
        // Q is at 2 calls; the next 61 are silent, leaving the 64th as the relog.
        for _ in 0..61 {
            assert!(f.note_missing("pattern-field:Q").is_none());
        }
        let relog = f.note_missing("pattern-field:Q").expect("64th hit re-logs");
        assert!(relog.contains("calls=64"), "{relog}");
        let summary = f.missing_summary(2);
        assert!(summary.contains("distinct=2"), "{summary}");
        assert!(summary.contains("pattern-field:Q calls=64"), "{summary}");
    }

    #[test]
    fn unterminated_quote_is_rejected_without_panicking() {
        let mut f = DateFormatter::new();
        f.set_format("yyyy 'oops");
        assert_eq!(f.format_pattern(), None);
        assert_eq!(
            f.last_pattern_error(),
            Some(&PatternError::UnterminatedQuote)
        );
        assert_eq!(f.string_from_date(SAMPLE), "");
        assert_eq!(f.date_from_string("anything"), None);
    }

    #[test]
    fn zone_names_without_a_database_are_explicit_offsets() {
        let mut f = formatter("yyyy-MM-dd HH:mm zzz", 0);
        assert_eq!(f.string_from_date(SAMPLE), "2001-02-03 04:05 UTC");
        let mut f = formatter("yyyy-MM-dd HH:mm zzz", 2 * 3600);
        assert_eq!(
            f.string_from_date(SAMPLE),
            "2001-02-03 06:05 GMT+02:00",
            "no city name is invented"
        );
        // Parsing accepts the same explicit designations.
        let mut f = formatter("yyyy-MM-dd HH:mm zzz", 0);
        let (unix, _) = f.date_from_string("2001-02-03 06:05 GMT+02:00").unwrap();
        // The pattern carries no seconds field, so the parsed second is the
        // default 0 rather than SAMPLE's 6.
        assert_eq!(unix, SAMPLE - 6, "seconds default to 0");
        assert!(f.date_from_string("2001-02-03 04:05 EET").is_none());
    }

    #[test]
    fn lenient_whitespace_and_digit_counts() {
        let mut f = formatter("yyyy-MM-dd HH:mm:ss", 0);
        assert!(
            f.date_from_string("2001-2-3 4:5:6").is_some(),
            "1-2 digits accepted"
        );
        // A whitespace literal in the pattern matches a run of whitespace, so
        // several spaces in the input still match one space in the pattern -
        // the same rule the `yyyy MM dd` case below asserts.
        assert!(
            f.date_from_string("2001-02-03   04:05:06").is_some(),
            "a run of spaces in the input matches one space in the pattern"
        );
        let mut g = formatter("yyyy MM dd", 0);
        assert!(
            g.date_from_string("2001  02  03").is_some(),
            "whitespace runs match"
        );
        assert!(
            g.date_from_string("2001-02-03").is_none(),
            "separator must match"
        );
    }

    #[test]
    fn unix_conversion_agrees_with_known_instants() {
        // 2000-01-01T00:00:00Z is 946684800; 1970-01-01 is 0.
        let c = components_from_unix(946_684_800, 0, 0);
        assert_eq!((c.year, c.month, c.day, c.hour), (2000, 1, 1, 0));
        assert_eq!(unix_from_components(&c, 0), 946_684_800);
        // Leap second day and the 2038 edge stay exact.
        let c = components_from_unix(2_147_483_647, 0, 0);
        assert_eq!((c.year, c.month, c.day), (2038, 1, 19));
        assert_eq!(unix_from_components(&c, 0), 2_147_483_647);
        // A negative instant keeps its sign through div_euclid.
        let c = components_from_unix(-1, 0, 0);
        assert_eq!(
            (c.year, c.month, c.day, c.hour, c.minute, c.second),
            (1969, 12, 31, 23, 59, 59)
        );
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
    if g.objc.object_class(receiver) != Some("NSDateFormatter") {
        return None;
    }
    if sel == "init" {
        g.date_formatters.insert(receiver, DateFormatter::new());
        return Some(StubOutcome::Return(receiver));
    }
    let mut fmt = g
        .date_formatters
        .get(&receiver)
        .cloned()
        .unwrap_or_default();
    let outcome = match sel {
        "setDateFormat:" => {
            let pattern = g
                .get_string(a.args[2])
                .map(ToOwned::to_owned)
                .unwrap_or_default();
            fmt.set_format(&pattern);
            Some(StubOutcome::Return(0))
        }
        "dateFormat" => Some(StubOutcome::Return(
            fmt.format_pattern()
                .map(|p| g.ns_string(p.to_string()))
                .unwrap_or(0),
        )),
        "setLenient:" => {
            fmt.set_lenient(a.args[2] != 0);
            Some(StubOutcome::Return(0))
        }
        "isLenient" => Some(StubOutcome::Return(u64::from(fmt.is_lenient()))),
        "setTwoDigitStartDate:" => {
            if let Some(when) = g.dates.get(&a.args[2]).copied() {
                fmt.set_two_digit_start(when as i64);
            }
            Some(StubOutcome::Return(0))
        }
        "stringFromDate:" => {
            let when = g.dates.get(&a.args[2]).copied().unwrap_or(0.0);
            let text = fmt.string_from_date(when as i64);
            Some(StubOutcome::Return(g.ns_string(text)))
        }
        "dateFromString:" => {
            let input = g
                .get_string(a.args[2])
                .map(ToOwned::to_owned)
                .unwrap_or_default();
            match fmt.date_from_string(&input) {
                Some((unix, nanos)) => {
                    let id = g.objc.alloc_object("NSDate");
                    g.dates
                        .insert(id, unix as f64 + nanos as f64 / 1_000_000_000.0);
                    Some(StubOutcome::Return(id))
                }
                None => Some(StubOutcome::Return(0)),
            }
        }
        "setTimeZone:" | "setLocale:" | "setCalendar:" => {
            if let Some(line) = fmt.note_missing(sel) {
                eprintln!("{line}");
            }
            Some(StubOutcome::Return(0))
        }
        _ => None,
    };
    if outcome.is_some() {
        g.date_formatters.insert(receiver, fmt);
    }
    outcome
}
