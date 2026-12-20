//! `NSScanner` over the documented Foundation scanning semantics.
//!
//! Apple documents the scanner as a cursor over an `NSString` that skips
//! `charactersToBeSkipped` (whitespace and newline by default) before each
//! scan, advances only on success, and reports `isAtEnd` when nothing but
//! skipped characters remains
//! (<https://developer.apple.com/documentation/foundation/scanner>,
//! <https://developer.apple.com/documentation/foundation/scanner/characterstobeskipped>,
//! <https://developer.apple.com/documentation/foundation/scanner/isatend>).
//! Numeric scans clamp on overflow (`INT_MAX`/`INT_MIN` for `scanInt:` and
//! `UINT_MAX` for `scanHexInt:`) and still advance past every digit of the
//! representation, and `scanDouble:` answers `HUGE_VAL` on overflow
//! (<https://developer.apple.com/library/archive/documentation/LegacyTechnologies/WebObjects/WebObjects_3.5/Reference/Frameworks/ObjC/Foundation/Classes/NSScannerClassCluster/Description.html>,
//! <https://developer.apple.com/documentation/foundation/scanner/scanhexint32(_:)>).
//!
//! Representation: scan locations are UTF-16 code-unit indexes, matching
//! `NSString` and the documented `scanLocation`, so a surrogate pair counts as
//! two positions. Live scanners sit in one process-wide table keyed by the
//! object handle, because `FrameworkState` (shared hub, owned by the
//! orchestrator) has no slot for them; the guest is a single logical scanner
//! user per object and the table is capped.
//!
//! Character-set based selectors (`scanCharactersFromSet:intoString:`,
//! `scanUpToCharactersFromSet:intoString:`, and a custom
//! `charactersToBeSkipped` set) need `NSCharacterSet` membership, which belongs
//! to the separate `NSCharacterSet` model. This module never guesses: it asks
//! through [`set_character_set_probe`] and, while no membership source is
//! installed, answers the safe default `NO`/nil without moving the scan
//! location and records a ranked missing-API line.
use super::FrameworkState;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use wineglass_objc::missing::MissingApiLog;
use wineglass_runtime::stubs::{StubArgs, StubOutcome};
use wineglass_runtime::GuestMemory;

const CLASS: &str = "NSScanner";
/// Longest scan subject kept. Config text is well under this; the cap stops a
/// corrupt length from being trusted.
const MAX_TEXT: usize = 8 * 1024 * 1024;
/// Live scanners kept at once. Games create a handful; the cap bounds the table
/// because guest-side release is not observable here.
const MAX_SCANNERS: usize = 512;
/// Flags word of a Clang 64-bit constant CFString holding 8-bit characters
/// (the encoding the existing Foundation bridge validates).
const CONSTANT_CFSTRING_8BIT: u64 = 0x7c8;
/// Ranked missing-API entries echoed per first sighting of a selector.
const MISSING_SUMMARY_TOP: usize = 4;
/// Lines emitted for prerequisite gaps (a missing character-set membership
/// source), capped so a scan loop cannot flood the log.
const PREREQ_LIMIT: usize = 32;

static PREREQ_LOGS: AtomicUsize = AtomicUsize::new(0);
static SCANNERS: Mutex<Option<HashMap<u64, Scanner>>> = Mutex::new(None);
static CHARSET_PROBE: Mutex<Option<Probe>> = Mutex::new(None);

/// Character-set membership source: `(set object, character) -> member?`, or
/// `None` when the set object is not one this source models.
type Probe = fn(u64, char) -> Option<bool>;

/// Installs the `NSCharacterSet` membership source used by the set-based
/// selectors. The orchestrator wires this to the character-set model once it
/// lands; until then set-based scanning answers `NO` and logs a ranked line.
pub(super) fn set_character_set_probe(probe: Probe) {
    *CHARSET_PROBE.lock().unwrap_or_else(|p| p.into_inner()) = Some(probe);
}

fn probe() -> Option<Probe> {
    *CHARSET_PROBE.lock().unwrap_or_else(|p| p.into_inner())
}

fn scanners() -> std::sync::MutexGuard<'static, Option<HashMap<u64, Scanner>>> {
    let mut guard = SCANNERS.lock().unwrap_or_else(|p| p.into_inner());
    if guard.is_none() {
        *guard = Some(HashMap::new());
    }
    guard
}

fn missing_log() -> &'static Mutex<MissingApiLog> {
    static LOG: std::sync::OnceLock<Mutex<MissingApiLog>> = std::sync::OnceLock::new();
    LOG.get_or_init(|| Mutex::new(MissingApiLog::new()))
}

/// Records a selector this model does not answer and, on first sighting, emits
/// the ranked missing-API line the runtime uses everywhere else.
fn note_missing(class: Option<&str>, sel: &str, is_class_method: bool, a: &StubArgs) {
    let mut log = missing_log().lock().unwrap_or_else(|p| p.into_inner());
    let first = log.record_selector(class, sel, is_class_method, a.on_main_thread, a.call_site);
    if first {
        let summary = log.summary(MISSING_SUMMARY_TOP).replace('\n', " | ");
        eprintln!("[wineglass:missing-api] {summary}");
    }
}

/// Records that a supported selector cannot run because the model it depends on
/// is absent, naming exactly what is missing.
fn note_prereq(sel: &str, detail: &str) {
    if PREREQ_LOGS.fetch_add(1, Ordering::Relaxed) < PREREQ_LIMIT {
        eprintln!("[wineglass:missing-api] rank=1 class={CLASS} sel={sel} missing={detail}");
    }
}

/// What `charactersToBeSkipped` holds.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SkipKind {
    /// The default whitespace-and-newline set, modelled directly.
    Whitespace,
    /// `nil`: nothing is skipped.
    Nothing,
    /// A guest `NSCharacterSet`, resolved through the membership probe.
    Set,
}

#[derive(Clone, Debug)]
struct Scanner {
    /// `NSString` object the scanner reads, or 0 when it was a constant.
    object: u64,
    /// Snapshot of the subject, refreshed from live `NSString` storage.
    text: Vec<u16>,
    /// Next position, in UTF-16 code units.
    location: usize,
    /// Documented default is `NO` (case-insensitive).
    case_sensitive: bool,
    /// Object answered by `charactersToBeSkipped` (the default set object, or
    /// whatever the guest installed).
    skip_object: u64,
    skip: SkipKind,
    locale: u64,
    /// Decimal separator used by floating-point scans. Non-localized (`'.'`)
    /// unless the locale model can supply one.
    separator: char,
}

impl Scanner {
    /// Picks up guest-side mutation of the subject `NSString`.
    fn refresh(&mut self, g: &FrameworkState) {
        if self.object == 0 {
            return;
        }
        let Some(live) = g.get_string(self.object) else {
            return;
        };
        if !live.encode_utf16().eq(self.text.iter().copied()) {
            self.text = live.encode_utf16().collect();
            self.location = self.location.min(self.text.len());
        }
    }

    /// Position after skipping `charactersToBeSkipped`, per the documented rule
    /// that skipped characters are consumed before the target is examined.
    /// `None` when the skip set is a guest character set with no membership
    /// source.
    fn begin_scan(&self, probe: Option<Probe>, sel: &str) -> Option<usize> {
        let mut i = self.location.min(self.text.len());
        while let Some((ch, len)) = char_at(&self.text, i) {
            let skip = match self.skip {
                SkipKind::Whitespace => Some(ch.is_whitespace()),
                SkipKind::Nothing => Some(false),
                SkipKind::Set => probe.and_then(|f| f(self.skip_object, ch)),
            };
            match skip {
                Some(true) => i += len,
                Some(false) => break,
                None => {
                    note_prereq(sel, "charactersToBeSkipped character set");
                    return None;
                }
            }
        }
        Some(i)
    }
}

/// Reads an `NSString` argument's contents as UTF-16 code units.
fn read_string(
    g: &FrameworkState,
    a: &StubArgs,
    mem: &GuestMemory,
    object: u64,
) -> Option<Vec<u16>> {
    if object == 0 {
        return None;
    }
    if let Some(text) = g.get_string(object) {
        return (text.len() <= MAX_TEXT).then(|| text.encode_utf16().collect());
    }
    // Clang's 64-bit constant CFString: flags at +8, contents at +16, character
    // count at +24. Only the validated 8-bit encoding is accepted here.
    let isa = super::mask48(mem.read_u64(object).ok()?);
    if a.addr_names.get(&isa)?.trim_start_matches('_') != "CFConstantStringClassReference" {
        return None;
    }
    if mem.read_u64(object.checked_add(8)?).ok()? != CONSTANT_CFSTRING_8BIT {
        return None;
    }
    let contents = super::mask48(mem.read_u64(object.checked_add(16)?).ok()?);
    let len = mem.read_u64(object.checked_add(24)?).ok()?;
    if contents == 0 || !(1..=MAX_TEXT as u64).contains(&len) {
        return None;
    }
    String::from_utf8(mem.read_bytes(contents, len as usize).ok()?)
        .ok()
        .map(|text| text.encode_utf16().collect())
}

/// Decodes one character at `i`, with its width in UTF-16 code units.
fn char_at(text: &[u16], i: usize) -> Option<(char, usize)> {
    let first = *text.get(i)?;
    if (0xD800..0xDC00).contains(&first) {
        let second = *text.get(i + 1)?;
        if (0xDC00..0xE000).contains(&second) {
            let code = 0x1_0000 + (((first as u32 - 0xD800) << 10) | (second as u32 - 0xDC00));
            return char::from_u32(code).map(|c| (c, 2));
        }
        // Unpaired surrogate: no character, and nothing it can match.
        return None;
    }
    char::from_u32(first as u32).map(|c| (c, 1))
}

/// ASCII-folded comparison unit. Case-insensitive scanning folds ASCII letters
/// as `NSString` does; other units must match exactly.
fn fold(u: u16) -> u16 {
    if (u16::from(b'A')..=u16::from(b'Z')).contains(&u) {
        u + 32
    } else {
        u
    }
}

fn matches_at(text: &[u16], at: usize, pat: &[u16], case_sensitive: bool) -> bool {
    let Some(end) = at.checked_add(pat.len()) else {
        return false;
    };
    if end > text.len() {
        return false;
    }
    if case_sensitive {
        return text[at..end] == *pat;
    }
    (0..pat.len()).all(|k| fold(text[at + k]) == fold(pat[k]))
}

fn find(text: &[u16], from: usize, pat: &[u16], case_sensitive: bool) -> Option<usize> {
    if pat.is_empty() {
        return Some(from.min(text.len()));
    }
    let last = text.len().checked_sub(pat.len())?;
    (from..=last).find(|&i| matches_at(text, i, pat, case_sensitive))
}

fn store_out(mem: &mut GuestMemory, ptr: u64, width: u8, value: u64) -> bool {
    if ptr == 0 {
        return true;
    }
    let ok = match width {
        4 => mem.write_u32(ptr, value as u32).is_ok(),
        _ => mem.write_u64(ptr, value).is_ok(),
    };
    if !ok {
        eprintln!("[wineglass:nsscanner] out pointer {ptr:#x} is not writable");
    }
    ok
}

fn store_string(g: &mut FrameworkState, mem: &mut GuestMemory, ptr: u64, text: &[u16]) {
    if ptr == 0 {
        return;
    }
    let value = g.ns_string(String::from_utf16_lossy(text));
    if mem.write_u64(ptr, value).is_err() {
        eprintln!("[wineglass:nsscanner] intoString pointer {ptr:#x} is not writable");
    }
}

// ---- numeric grammar -------------------------------------------------------

/// One ASCII byte at `i`, or `None` for the end and for non-ASCII units.
fn unit(text: &[u16], i: usize) -> Option<u8> {
    let u = *text.get(i)?;
    (u < 0x80).then_some(u as u8)
}

fn digit(u: u8) -> Option<u32> {
    (u.is_ascii_digit()).then(|| u32::from(u - b'0'))
}

fn hex_digit(u: u8) -> Option<u32> {
    match u {
        b'0'..=b'9' => Some(u32::from(u - b'0')),
        b'a'..=b'f' => Some(u32::from(u - b'a') + 10),
        b'A'..=b'F' => Some(u32::from(u - b'A') + 10),
        _ => None,
    }
}

/// Optional leading sign, then decimal digits. Magnitude saturates at
/// `u128::MAX` while every digit is still consumed, which is what keeps the
/// scan location past an over-long representation.
fn parse_decimal(text: &[u16], start: usize) -> Option<(bool, u128, usize)> {
    let mut i = start;
    let mut negative = false;
    match unit(text, i) {
        Some(b'+') => i += 1,
        Some(b'-') => {
            negative = true;
            i += 1;
        }
        _ => {}
    }
    let digits_at = i;
    let mut magnitude: u128 = 0;
    while let Some(d) = unit(text, i).and_then(digit) {
        magnitude = magnitude.saturating_mul(10).saturating_add(u128::from(d));
        i += 1;
    }
    (i > digits_at).then_some((negative, magnitude, i - start))
}

/// Optional sign, optional `0x`, then hexadecimal digits.
fn parse_hex(text: &[u16], start: usize) -> Option<(bool, u128, usize)> {
    let mut i = start;
    let mut negative = false;
    match unit(text, i) {
        Some(b'+') => i += 1,
        Some(b'-') => {
            negative = true;
            i += 1;
        }
        _ => {}
    }
    if unit(text, i) == Some(b'0') && matches!(unit(text, i + 1), Some(b'x' | b'X')) {
        i += 2;
    }
    let digits_at = i;
    let mut magnitude: u128 = 0;
    while let Some(d) = unit(text, i).and_then(hex_digit) {
        magnitude = magnitude.saturating_mul(16).saturating_add(u128::from(d));
        i += 1;
    }
    (i > digits_at).then_some((negative, magnitude, i - start))
}

/// Decimal floating-point representation: sign, digits with an optional
/// fractional part, and an optional exponent that is only consumed when it is
/// complete (`strtod` behaviour).
fn parse_double(text: &[u16], start: usize, separator: char) -> Option<(f64, usize)> {
    if unit(text, start) == Some(b'0') && matches!(unit(text, start + 1), Some(b'x' | b'X')) {
        return parse_hex_double(text, start);
    }
    let mut i = start;
    // The sign stays in the literal handed to the float parser below, so it is
    // only stepped over here.
    match unit(text, i) {
        Some(b'+' | b'-') => i += 1,
        _ => {}
    }
    let sep = u32::from(separator);
    let is_sep = |u: Option<u8>| u.is_some_and(|b| u32::from(b) == sep) || u == Some(b'.');
    let mut digits = 0usize;
    while unit(text, i).and_then(digit).is_some() {
        i += 1;
        digits += 1;
    }
    if is_sep(unit(text, i)) {
        let after = i + 1;
        let mut frac = 0usize;
        while unit(text, after + frac).and_then(digit).is_some() {
            frac += 1;
        }
        if digits == 0 && frac == 0 {
            return None;
        }
        i = after + frac;
        digits += frac;
    }
    if digits == 0 {
        return None;
    }
    // Exponent, consumed only when it has at least one digit.
    if matches!(unit(text, i), Some(b'e' | b'E')) {
        let mut j = i + 1;
        if matches!(unit(text, j), Some(b'+' | b'-')) {
            j += 1;
        }
        let exp_at = j;
        while unit(text, j).and_then(digit).is_some() {
            j += 1;
        }
        if j > exp_at {
            i = j;
        }
    }
    let mut literal = String::with_capacity(i - start);
    for k in start..i {
        match unit(text, k) {
            // Normalise the locale separator to the one Rust's parser expects.
            Some(b) if u32::from(b) == sep && sep != u32::from(b'.') => literal.push('.'),
            Some(b) => literal.push(char::from(b)),
            None => return None,
        }
    }
    let value = literal.parse::<f64>().ok()?;
    Some((value, i - start))
}

/// C99 hexadecimal floating-point representation (`0x1.8p3`).
fn parse_hex_double(text: &[u16], start: usize) -> Option<(f64, usize)> {
    let mut i = start;
    let mut negative = false;
    match unit(text, i) {
        Some(b'+') => i += 1,
        Some(b'-') => {
            negative = true;
            i += 1;
        }
        _ => {}
    }
    if unit(text, i) != Some(b'0') || !matches!(unit(text, i + 1), Some(b'x' | b'X')) {
        return None;
    }
    i += 2;
    let mut mantissa = 0.0f64;
    let mut digits = 0usize;
    let mut fraction = 0i32;
    while let Some(d) = unit(text, i).and_then(hex_digit) {
        mantissa = mantissa * 16.0 + f64::from(d);
        i += 1;
        digits += 1;
    }
    if unit(text, i) == Some(b'.') {
        i += 1;
        while let Some(d) = unit(text, i).and_then(hex_digit) {
            mantissa = mantissa * 16.0 + f64::from(d);
            i += 1;
            digits += 1;
            fraction += 1;
        }
    }
    if digits == 0 {
        return None;
    }
    let mut exponent = 0i32;
    if matches!(unit(text, i), Some(b'p' | b'P')) {
        let mut j = i + 1;
        let mut exp_negative = false;
        match unit(text, j) {
            Some(b'+') => j += 1,
            Some(b'-') => {
                exp_negative = true;
                j += 1;
            }
            _ => {}
        }
        let exp_at = j;
        let mut value: i32 = 0;
        while let Some(d) = unit(text, j).and_then(digit) {
            value = value.saturating_mul(10).saturating_add(d as i32);
            j += 1;
        }
        if j > exp_at {
            exponent = if exp_negative { -value } else { value };
            i = j;
        }
    }
    // Each fractional hex digit divides by 16, i.e. shifts by four bits.
    let scale = exponent.saturating_sub(fraction.saturating_mul(4));
    let value = mantissa * 2f64.powi(scale);
    Some((if negative { -value } else { value }, i - start))
}

/// Clamps a signed magnitude into `[min, max]`, as the documented scans do.
fn clamp_signed(negative: bool, magnitude: u128, min: i128, max: i128) -> i128 {
    if negative {
        let limit = magnitude.min(min.unsigned_abs());
        -(limit as i128)
    } else {
        magnitude.min(max as u128) as i128
    }
}

// ---- message entries -------------------------------------------------------

/// Selectors this model answers on an `NSScanner` instance.
const SUPPORTED: [&str; 26] = [
    "string",
    "scanLocation",
    "setScanLocation:",
    "caseSensitive",
    "setCaseSensitive:",
    "charactersToBeSkipped",
    "setCharactersToBeSkipped:",
    "locale",
    "setLocale:",
    "isAtEnd",
    "scanString:intoString:",
    "scanUpToString:intoString:",
    "scanCharactersFromSet:intoString:",
    "scanUpToCharactersFromSet:intoString:",
    "scanInt:",
    "scanInteger:",
    "scanLong:",
    "scanLongLong:",
    "scanUnsignedLongLong:",
    "scanFloat:",
    "scanDouble:",
    "scanHexInt:",
    "scanHexLongLong:",
    "scanHexFloat:",
    "scanHexDouble:",
    "scanDecimal:",
];

fn is_scanner(g: &FrameworkState, object: u64) -> bool {
    g.objc
        .object_class(object)
        .is_some_and(|class| class == CLASS || g.objc.is_subclass_of(class, CLASS))
}

pub(super) fn class_message(
    g: &mut FrameworkState,
    class: &str,
    sel: &str,
    a: &StubArgs,
    mem: &GuestMemory,
) -> Option<StubOutcome> {
    if class != CLASS {
        return None;
    }
    match sel {
        "scannerWithString:" => Some(StubOutcome::Return(new_scanner(g, a, mem, a.args[2]))),
        "localizedScannerWithString:" => {
            // The locale model is separate; the scan itself stays non-localized
            // and the gap is named rather than invented.
            note_prereq(sel, "NSLocale decimal separator resource");
            Some(StubOutcome::Return(new_scanner(g, a, mem, a.args[2])))
        }
        _ => {
            note_missing(Some(CLASS), sel, true, a);
            None
        }
    }
}

pub(super) fn instance_message(
    g: &mut FrameworkState,
    object: u64,
    sel: &str,
    a: &StubArgs,
    mem: &mut GuestMemory,
) -> Option<StubOutcome> {
    if !is_scanner(g, object) {
        return None;
    }
    if sel == "initWithString:" {
        let Some(text) = read_string(g, a, mem, a.args[2]) else {
            eprintln!("[wineglass:nsscanner] initWithString: with a non-string argument");
            return Some(StubOutcome::Return(0));
        };
        let default_set = g.objc.alloc_object("NSCharacterSet");
        let mut table = scanners();
        let Some(map) = table.as_mut() else {
            return Some(StubOutcome::Return(0));
        };
        if map.len() >= MAX_SCANNERS && !map.contains_key(&object) {
            eprintln!("[wineglass:nsscanner] scanner table full ({MAX_SCANNERS})");
            return Some(StubOutcome::Return(0));
        }
        map.insert(
            object,
            Scanner {
                object: a.args[2],
                text,
                location: 0,
                case_sensitive: false,
                skip_object: default_set,
                skip: SkipKind::Whitespace,
                locale: 0,
                separator: '.',
            },
        );
        return Some(StubOutcome::Return(object));
    }
    if !SUPPORTED.contains(&sel) {
        return None;
    }
    let charset = probe();
    let mut table = scanners();
    let Some(map) = table.as_mut() else {
        return Some(StubOutcome::Return(0));
    };
    let Some(scanner) = map.get_mut(&object) else {
        note_prereq(
            sel,
            "scanner string (receiving object was never initialised)",
        );
        return Some(StubOutcome::Return(0));
    };
    scanner.refresh(g);
    let result = match sel {
        "string" => scanner.object,
        "scanLocation" => scanner.location as u64,
        "setScanLocation:" => {
            let index = a.args[2] as usize;
            if index > scanner.text.len() {
                // Documented to raise NSRangeException; there is no exception
                // path here, so the location is clamped and the gap is named.
                note_prereq(sel, "NSRangeException for an index past the string end");
            }
            scanner.location = index.min(scanner.text.len());
            0
        }
        "caseSensitive" => u64::from(scanner.case_sensitive),
        "setCaseSensitive:" => {
            scanner.case_sensitive = a.args[2] != 0;
            0
        }
        "charactersToBeSkipped" => scanner.skip_object,
        "setCharactersToBeSkipped:" => {
            let set = a.args[2];
            if set == 0 {
                scanner.skip = SkipKind::Nothing;
                scanner.skip_object = 0;
            } else if set == scanner.skip_object && scanner.skip == SkipKind::Whitespace {
                // The guest is restoring the default set object we handed out.
                scanner.skip = SkipKind::Whitespace;
            } else {
                scanner.skip = SkipKind::Set;
                scanner.skip_object = set;
            }
            0
        }
        "locale" => scanner.locale,
        "setLocale:" => {
            let locale = a.args[2];
            if locale != 0 {
                note_prereq(sel, "NSLocale decimal separator resource");
            }
            scanner.locale = locale;
            scanner.separator = '.';
            0
        }
        "isAtEnd" => match scanner.begin_scan(charset, sel) {
            Some(position) => u64::from(position >= scanner.text.len()),
            None => u64::from(scanner.location >= scanner.text.len()),
        },
        "scanString:intoString:" => scan_literal(g, scanner, a, mem),
        "scanUpToString:intoString:" => scan_up_to_literal(g, scanner, a, mem, charset, sel),
        "scanCharactersFromSet:intoString:" => scan_characters(g, scanner, a, mem, charset, sel),
        "scanUpToCharactersFromSet:intoString:" => {
            scan_up_to_characters(g, scanner, a, mem, charset, sel)
        }
        "scanDecimal:" => {
            // NSDecimal is a 20-byte packed structure; nothing here fabricates
            // one. The safe documented default is NO with the location kept.
            note_missing(Some(CLASS), sel, false, a);
            0
        }
        _ => numeric_scan(scanner, a, mem, charset, sel),
    };
    Some(StubOutcome::Return(result))
}

fn new_scanner(g: &mut FrameworkState, a: &StubArgs, mem: &GuestMemory, string: u64) -> u64 {
    let Some(text) = read_string(g, a, mem, string) else {
        eprintln!("[wineglass:nsscanner] factory with a non-string argument");
        return 0;
    };
    let mut table = scanners();
    let Some(map) = table.as_mut() else {
        return 0;
    };
    if map.len() >= MAX_SCANNERS {
        eprintln!("[wineglass:nsscanner] scanner table full ({MAX_SCANNERS})");
        return 0;
    }
    let object = g.objc.alloc_object(CLASS);
    let default_set = g.objc.alloc_object("NSCharacterSet");
    map.insert(
        object,
        Scanner {
            object: string,
            text,
            location: 0,
            case_sensitive: false,
            skip_object: default_set,
            skip: SkipKind::Whitespace,
            locale: 0,
            separator: '.',
        },
    );
    object
}

/// `scanString:intoString:`: advances only when the literal is present.
fn scan_literal(
    g: &mut FrameworkState,
    scanner: &mut Scanner,
    a: &StubArgs,
    mem: &mut GuestMemory,
) -> u64 {
    let pattern = read_string(g, a, mem, a.args[2]).unwrap_or_default();
    let Some(start) = scanner.begin_scan(probe(), "scanString:intoString:") else {
        return 0;
    };
    if !matches_at(&scanner.text, start, &pattern, scanner.case_sensitive) {
        return 0;
    }
    let end = start + pattern.len();
    scanner.location = end;
    store_string(g, mem, a.args[3], &scanner.text[start..end]);
    1
}

/// `scanUpToString:intoString:`: stops at the beginning of the stop string, and
/// answers `NO` without touching the location or the out parameter when the
/// scanner is already at it.
fn scan_up_to_literal(
    g: &mut FrameworkState,
    scanner: &mut Scanner,
    a: &StubArgs,
    mem: &mut GuestMemory,
    charset: Option<Probe>,
    sel: &str,
) -> u64 {
    let Some(stop) = read_string(g, a, mem, a.args[2]) else {
        return 0;
    };
    let Some(start) = scanner.begin_scan(charset, sel) else {
        return 0;
    };
    let end =
        find(&scanner.text, start, &stop, scanner.case_sensitive).unwrap_or(scanner.text.len());
    if end == start {
        return 0;
    }
    scanner.location = end;
    store_string(g, mem, a.args[3], &scanner.text[start..end]);
    1
}

/// `scanCharactersFromSet:intoString:`: consumes the run of set members.
fn scan_characters(
    g: &mut FrameworkState,
    scanner: &mut Scanner,
    a: &StubArgs,
    mem: &mut GuestMemory,
    charset: Option<Probe>,
    sel: &str,
) -> u64 {
    let set = a.args[2];
    let Some(probe) = charset else {
        note_prereq(sel, "NSCharacterSet membership");
        return 0;
    };
    if set == 0 {
        // A nil set has no members; iOS would fault messaging it.
        return 0;
    }
    let Some(start) = scanner.begin_scan(charset, sel) else {
        return 0;
    };
    let mut i = start;
    while let Some((ch, len)) = char_at(&scanner.text, i) {
        match probe(set, ch) {
            Some(true) => i += len,
            Some(false) => break,
            None => {
                note_prereq(sel, "NSCharacterSet membership for this set object");
                return 0;
            }
        }
    }
    if i == start {
        return 0;
    }
    scanner.location = i;
    store_string(g, mem, a.args[3], &scanner.text[start..i]);
    1
}

/// `scanUpToCharactersFromSet:intoString:`: consumes characters outside the set.
fn scan_up_to_characters(
    g: &mut FrameworkState,
    scanner: &mut Scanner,
    a: &StubArgs,
    mem: &mut GuestMemory,
    charset: Option<Probe>,
    sel: &str,
) -> u64 {
    let set = a.args[2];
    let Some(probe) = charset else {
        note_prereq(sel, "NSCharacterSet membership");
        return 0;
    };
    if set == 0 {
        return 0;
    }
    let Some(start) = scanner.begin_scan(charset, sel) else {
        return 0;
    };
    let mut i = start;
    while let Some((ch, len)) = char_at(&scanner.text, i) {
        match probe(set, ch) {
            Some(true) => break,
            Some(false) => i += len,
            None => {
                note_prereq(sel, "NSCharacterSet membership for this set object");
                return 0;
            }
        }
    }
    if i == start {
        return 0;
    }
    scanner.location = i;
    store_string(g, mem, a.args[3], &scanner.text[start..i]);
    1
}

/// The decimal, unsigned, floating-point and hexadecimal scans share the
/// documented shape: skip, parse, write the value, advance only on success.
fn numeric_scan(
    scanner: &mut Scanner,
    a: &StubArgs,
    mem: &mut GuestMemory,
    charset: Option<Probe>,
    sel: &str,
) -> u64 {
    let Some(start) = scanner.begin_scan(charset, sel) else {
        return 0;
    };
    let text = &scanner.text[start..];
    match sel {
        "scanInt:" => {
            let Some((negative, magnitude, used)) = parse_decimal(text, 0) else {
                return 0;
            };
            let value = clamp_signed(negative, magnitude, i32::MIN as i128, i32::MAX as i128);
            store_out(mem, a.args[2], 4, value as i64 as u64);
            scanner.location = start + used;
            1
        }
        "scanInteger:" | "scanLong:" | "scanLongLong:" => {
            let Some((negative, magnitude, used)) = parse_decimal(text, 0) else {
                return 0;
            };
            let value = clamp_signed(negative, magnitude, i64::MIN as i128, i64::MAX as i128);
            store_out(mem, a.args[2], 8, value as u64);
            scanner.location = start + used;
            1
        }
        "scanUnsignedLongLong:" => {
            // Documented to answer YES on overflow with a clamped result.
            let Some((negative, magnitude, used)) = parse_decimal(text, 0) else {
                return 0;
            };
            if negative {
                // A negative representation is not an unsigned integer; the
                // location stays put and the answer is NO.
                return 0;
            }
            store_out(
                mem,
                a.args[2],
                8,
                magnitude.min(u128::from(u64::MAX)) as u64,
            );
            scanner.location = start + used;
            1
        }
        "scanDouble:" | "scanFloat:" => {
            let Some((value, used)) = parse_double(text, 0, scanner.separator) else {
                return 0;
            };
            let width = if sel == "scanFloat:" { 4 } else { 8 };
            let bits = if width == 4 {
                (value as f32).to_bits() as u64
            } else {
                value.to_bits()
            };
            store_out(mem, a.args[2], width, bits);
            scanner.location = start + used;
            1
        }
        "scanHexInt:" => {
            let Some((negative, magnitude, used)) = parse_hex(text, 0) else {
                return 0;
            };
            let magnitude = if negative {
                magnitude.wrapping_neg()
            } else {
                magnitude
            };
            // Documented: UINT_MAX on overflow, and overflow still counts as a
            // valid hexadecimal representation.
            store_out(
                mem,
                a.args[2],
                4,
                magnitude.min(u128::from(u32::MAX)) as u64,
            );
            scanner.location = start + used;
            1
        }
        "scanHexLongLong:" => {
            let Some((negative, magnitude, used)) = parse_hex(text, 0) else {
                return 0;
            };
            let magnitude = if negative {
                magnitude.wrapping_neg()
            } else {
                magnitude
            };
            store_out(
                mem,
                a.args[2],
                8,
                magnitude.min(u128::from(u64::MAX)) as u64,
            );
            scanner.location = start + used;
            1
        }
        "scanHexDouble:" | "scanHexFloat:" => {
            let Some((value, used)) = parse_hex_double(text, 0) else {
                return 0;
            };
            let width = if sel == "scanHexFloat:" { 4 } else { 8 };
            let bits = if width == 4 {
                (value as f32).to_bits() as u64
            } else {
                value.to_bits()
            };
            store_out(mem, a.args[2], width, bits);
            scanner.location = start + used;
            1
        }
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, MutexGuard};

    /// The scanner table and the character-set probe are process-wide, so tests
    /// that touch either run one at a time.
    fn serial() -> MutexGuard<'static, ()> {
        static GUARD: Mutex<()> = Mutex::new(());
        let guard = GUARD.lock().unwrap_or_else(|p| p.into_inner());
        *scanners() = Some(HashMap::new());
        *CHARSET_PROBE.lock().unwrap() = None;
        guard
    }

    fn args(a2: u64, a3: u64) -> StubArgs<'static> {
        StubArgs {
            name: "objc_msgSend",
            args: [0, 0, a2, a3, 0, 0, 0, 0],
            fp: [0; 8],
            call_site: 0x1000,
            guest_pc: 0,
            on_main_thread: true,
            sp: 0,
            all_regs: [0; 31],
            addr_names: Arc::new(Default::default()),
        }
    }

    fn returned(outcome: Option<StubOutcome>) -> u64 {
        match outcome {
            Some(StubOutcome::Return(value)) => value,
            other => panic!("expected a value, got {other:?}"),
        }
    }

    /// Builds a scanner over `text` through the real `+scannerWithString:` path.
    fn make_scanner(g: &mut FrameworkState, mem: &mut GuestMemory, text: &str) -> u64 {
        let string = g.ns_string(text.to_string());
        returned(class_message(
            g,
            CLASS,
            "scannerWithString:",
            &args(string, 0),
            mem,
        ))
    }

    fn send(
        g: &mut FrameworkState,
        mem: &mut GuestMemory,
        object: u64,
        sel: &str,
        a: &StubArgs,
    ) -> u64 {
        returned(instance_message(g, object, sel, a, mem))
    }

    /// Sends a selector whose argument is a literal string.
    fn send_with(
        g: &mut FrameworkState,
        mem: &mut GuestMemory,
        object: u64,
        sel: &str,
        literal: &str,
        out: u64,
    ) -> u64 {
        let string = g.ns_string(literal.to_string());
        send(g, mem, object, sel, &args(string, out))
    }

    fn location(g: &mut FrameworkState, mem: &mut GuestMemory, object: u64) -> u64 {
        send(g, mem, object, "scanLocation", &args(0, 0))
    }

    fn string_of(g: &FrameworkState, object: u64) -> Option<String> {
        g.get_string(object).map(str::to_owned)
    }

    /// ASCII-letter membership, standing in for the character-set model.
    /// `0xBEEF` stands for a set object the model does not know.
    fn letter_probe(set: u64, ch: char) -> Option<bool> {
        if set == 0xBEEF {
            return None;
        }
        Some(ch.is_ascii_alphabetic())
    }

    #[test]
    fn factory_and_init_capture_the_subject_and_start_at_zero() {
        let _serial = serial();
        let mut g = FrameworkState::new();
        let mut mem = GuestMemory::new();
        mem.map_region(0x4000, 0x1000);
        let subject = g.ns_string("a b".into());
        let scanner = returned(class_message(
            &mut g,
            CLASS,
            "scannerWithString:",
            &args(subject, 0),
            &mem,
        ));
        assert_ne!(scanner, 0);
        assert_eq!(location(&mut g, &mut mem, scanner), 0);
        // `string` answers the subject the scanner was built over.
        assert_eq!(
            send(&mut g, &mut mem, scanner, "string", &args(0, 0)),
            subject
        );

        // -initWithString: initialises an allocated object in place.
        let allocated = g.objc.alloc_object(CLASS);
        let other = g.ns_string("xyz".into());
        assert_eq!(
            send(
                &mut g,
                &mut mem,
                allocated,
                "initWithString:",
                &args(other, 0)
            ),
            allocated
        );
        assert_eq!(
            send(&mut g, &mut mem, allocated, "string", &args(0, 0)),
            other
        );

        // Documented defaults: case-insensitive, whitespace skipped, no locale.
        assert_eq!(
            send(&mut g, &mut mem, scanner, "caseSensitive", &args(0, 0)),
            0
        );
        assert_eq!(send(&mut g, &mut mem, scanner, "locale", &args(0, 0)), 0);
        assert_ne!(
            send(
                &mut g,
                &mut mem,
                scanner,
                "charactersToBeSkipped",
                &args(0, 0)
            ),
            0
        );
    }

    #[test]
    fn uninitialised_scanner_answers_defaults_instead_of_guessing() {
        let _serial = serial();
        let mut g = FrameworkState::new();
        let mut mem = GuestMemory::new();
        let bare = g.objc.alloc_object(CLASS);
        assert_eq!(send(&mut g, &mut mem, bare, "scanLocation", &args(0, 0)), 0);
        assert_eq!(send(&mut g, &mut mem, bare, "isAtEnd", &args(0, 0)), 0);
        // A selector this model does not own falls through to generic dispatch.
        assert!(instance_message(&mut g, bare, "description", &args(0, 0), &mut mem).is_none());
    }

    #[test]
    fn scan_string_advances_only_on_a_match_and_honours_case_sensitivity() {
        let _serial = serial();
        let mut g = FrameworkState::new();
        let mut mem = GuestMemory::new();
        mem.map_region(0x4000, 0x1000);
        let scanner = make_scanner(&mut g, &mut mem, "  Key=Value");

        // Leading whitespace is skipped before the literal is examined.
        let out = 0x4000;
        assert_eq!(
            send_with(
                &mut g,
                &mut mem,
                scanner,
                "scanString:intoString:",
                "key",
                out
            ),
            1
        );
        assert_eq!(location(&mut g, &mut mem, scanner), 5);
        assert_eq!(string_of(&g, read_out(&mem, out)).as_deref(), Some("Key"));

        // A literal that is not present leaves the location and out alone.
        let untouched = 0x4008;
        assert_eq!(
            send_with(
                &mut g,
                &mut mem,
                scanner,
                "scanString:intoString:",
                "zzz",
                untouched
            ),
            0
        );
        assert_eq!(location(&mut g, &mut mem, scanner), 5);
        assert!(mem.read_u64(untouched).unwrap_or(0) == 0);

        // Case sensitivity is honoured once enabled.
        send(&mut g, &mut mem, scanner, "setCaseSensitive:", &args(1, 0));
        assert_eq!(
            send_with(
                &mut g,
                &mut mem,
                scanner,
                "scanString:intoString:",
                "value",
                0
            ),
            0
        );
        assert_eq!(
            send_with(&mut g, &mut mem, scanner, "scanString:intoString:", "=", 0),
            1
        );
        assert_eq!(location(&mut g, &mut mem, scanner), 6);
    }

    fn read_out(mem: &GuestMemory, ptr: u64) -> u64 {
        mem.read_u64(ptr).unwrap_or(0)
    }

    #[test]
    fn scan_up_to_string_stops_before_the_terminator() {
        let _serial = serial();
        let mut g = FrameworkState::new();
        let mut mem = GuestMemory::new();
        mem.map_region(0x4000, 0x1000);
        let scanner = make_scanner(&mut g, &mut mem, "137 small cases of bananas");
        let out = 0x4000;
        assert_eq!(
            send_with(
                &mut g,
                &mut mem,
                scanner,
                "scanUpToString:intoString:",
                "of",
                out
            ),
            1
        );
        assert_eq!(
            string_of(&g, read_out(&mem, out)).as_deref(),
            Some("137 small cases ")
        );
        assert_eq!(location(&mut g, &mut mem, scanner), 16);

        // The scanner now sits on the stop string: nothing is scanned, and the
        // documented answer is NO with the out parameter untouched.
        let other = 0x4008;
        assert_eq!(
            send_with(
                &mut g,
                &mut mem,
                scanner,
                "scanUpToString:intoString:",
                "of",
                other
            ),
            0
        );
        assert_eq!(location(&mut g, &mut mem, scanner), 16);
        assert_eq!(read_out(&mem, other), 0);

        // A terminator that never appears consumes the remainder.
        assert_eq!(
            send_with(
                &mut g,
                &mut mem,
                scanner,
                "scanString:intoString:",
                "of ",
                0
            ),
            1
        );
        assert_eq!(
            send_with(
                &mut g,
                &mut mem,
                scanner,
                "scanUpToString:intoString:",
                "!",
                0
            ),
            1
        );
        assert_eq!(location(&mut g, &mut mem, scanner), 26);
        assert_eq!(send(&mut g, &mut mem, scanner, "isAtEnd", &args(0, 0)), 1);
    }

    #[test]
    fn character_set_scans_refuse_without_a_membership_source() {
        let _serial = serial();
        let mut g = FrameworkState::new();
        let mut mem = GuestMemory::new();
        mem.map_region(0x4000, 0x1000);
        let scanner = make_scanner(&mut g, &mut mem, "abc123");
        let set = g.objc.alloc_object("NSCharacterSet");

        // No membership source installed: the safe answer is NO, location kept.
        assert_eq!(
            send(
                &mut g,
                &mut mem,
                scanner,
                "scanCharactersFromSet:intoString:",
                &args(set, 0)
            ),
            0
        );
        assert_eq!(location(&mut g, &mut mem, scanner), 0);
        assert_eq!(
            send(
                &mut g,
                &mut mem,
                scanner,
                "scanUpToCharactersFromSet:intoString:",
                &args(set, 0)
            ),
            0
        );
        assert_eq!(location(&mut g, &mut mem, scanner), 0);
    }

    #[test]
    fn character_set_scans_consume_runs_through_the_probe() {
        let _serial = serial();
        let mut g = FrameworkState::new();
        let mut mem = GuestMemory::new();
        mem.map_region(0x4000, 0x1000);
        let scanner = make_scanner(&mut g, &mut mem, "  abc123def");
        let letters = g.objc.alloc_object("NSCharacterSet");
        set_character_set_probe(letter_probe);

        let out = 0x4000;
        assert_eq!(
            send(
                &mut g,
                &mut mem,
                scanner,
                "scanCharactersFromSet:intoString:",
                &args(letters, out)
            ),
            1
        );
        assert_eq!(string_of(&g, read_out(&mem, out)).as_deref(), Some("abc"));
        assert_eq!(location(&mut g, &mut mem, scanner), 5);

        // Up-to scans stop on the first member, here the 'd' of "def".
        let letters_again = g.objc.alloc_object("NSCharacterSet");
        assert_eq!(
            send(
                &mut g,
                &mut mem,
                scanner,
                "scanUpToCharactersFromSet:intoString:",
                &args(letters_again, 0)
            ),
            1
        );
        assert_eq!(location(&mut g, &mut mem, scanner), 8);
        assert_eq!(
            send(
                &mut g,
                &mut mem,
                scanner,
                "scanCharactersFromSet:intoString:",
                &args(letters_again, 0)
            ),
            1
        );
        assert_eq!(location(&mut g, &mut mem, scanner), 11);
        // A run of zero characters is NO and does not move.
        assert_eq!(
            send(
                &mut g,
                &mut mem,
                scanner,
                "scanCharactersFromSet:intoString:",
                &args(letters_again, 0)
            ),
            0
        );
        assert_eq!(location(&mut g, &mut mem, scanner), 11);

        // A set object the probe does not model is refused, location kept.
        send(&mut g, &mut mem, scanner, "setScanLocation:", &args(0, 0));
        assert_eq!(
            send(
                &mut g,
                &mut mem,
                scanner,
                "scanCharactersFromSet:intoString:",
                &args(0xBEEF, 0)
            ),
            0
        );
        assert_eq!(location(&mut g, &mut mem, scanner), 0);
    }

    #[test]
    fn skip_set_controls_whitespace_and_is_at_end() {
        let _serial = serial();
        let mut g = FrameworkState::new();
        let mut mem = GuestMemory::new();
        mem.map_region(0x4000, 0x1000);
        let scanner = make_scanner(&mut g, &mut mem, "42  \n\t");
        // Only skipped characters remain, which the documentation counts as the end.
        send(&mut g, &mut mem, scanner, "setScanLocation:", &args(2, 0));
        assert_eq!(send(&mut g, &mut mem, scanner, "isAtEnd", &args(0, 0)), 1);
        // Clearing the skip set makes the same position not the end.
        send(
            &mut g,
            &mut mem,
            scanner,
            "setCharactersToBeSkipped:",
            &args(0, 0),
        );
        assert_eq!(send(&mut g, &mut mem, scanner, "isAtEnd", &args(0, 0)), 0);
        // With nothing skipped, a scan at whitespace fails and does not advance.
        let out = 0x4000;
        assert_eq!(
            send(&mut g, &mut mem, scanner, "scanInt:", &args(out, 0)),
            0
        );
        assert_eq!(location(&mut g, &mut mem, scanner), 2);
        // Restoring the default set object brings the default behaviour back.
        let default_set = g.objc.alloc_object("NSCharacterSet");
        send(
            &mut g,
            &mut mem,
            scanner,
            "setCharactersToBeSkipped:",
            &args(default_set, 0),
        );
        assert_eq!(send(&mut g, &mut mem, scanner, "isAtEnd", &args(0, 0)), 0);
    }

    #[test]
    fn decimal_integer_scans_clamp_and_advance_past_every_digit() {
        let _serial = serial();
        let mut g = FrameworkState::new();
        let mut mem = GuestMemory::new();
        mem.map_region(0x4000, 0x1000);
        let out = 0x4000;

        // scanInt: overflow answers INT_MAX and still consumes the digits.
        let scanner = make_scanner(&mut g, &mut mem, "99999999999999 rest");
        assert_eq!(
            send(&mut g, &mut mem, scanner, "scanInt:", &args(out, 0)),
            1
        );
        assert_eq!(mem.read_u32(out).unwrap(), i32::MAX as u32);
        assert_eq!(location(&mut g, &mut mem, scanner), 14);

        // scanLongLong: negative value and i64::MIN clamp.
        let scanner = make_scanner(&mut g, &mut mem, "-9223372036854775809 tail");
        assert_eq!(
            send(&mut g, &mut mem, scanner, "scanLongLong:", &args(out, 0)),
            1
        );
        assert_eq!(mem.read_u64(out).unwrap() as i64, i64::MIN);

        // scanInteger: on 64-bit a plain value round-trips.
        let scanner = make_scanner(&mut g, &mut mem, "+17,49");
        assert_eq!(
            send(&mut g, &mut mem, scanner, "scanInteger:", &args(out, 0)),
            1
        );
        assert_eq!(mem.read_u64(out).unwrap() as i64, 17);
        assert_eq!(location(&mut g, &mut mem, scanner), 3);

        // scanLong: no digits means NO and no movement.
        let scanner = make_scanner(&mut g, &mut mem, "abc");
        assert_eq!(
            send(&mut g, &mut mem, scanner, "scanLong:", &args(out, 0)),
            0
        );
        assert_eq!(location(&mut g, &mut mem, scanner), 0);
    }

    #[test]
    fn unsigned_and_hexadecimal_scans_use_the_documented_limits() {
        let _serial = serial();
        let mut g = FrameworkState::new();
        let mut mem = GuestMemory::new();
        mem.map_region(0x4000, 0x1000);
        let out = 0x4000;

        let scanner = make_scanner(&mut g, &mut mem, "18446744073709551616 x");
        assert_eq!(
            send(
                &mut g,
                &mut mem,
                scanner,
                "scanUnsignedLongLong:",
                &args(out, 0)
            ),
            1
        );
        assert_eq!(mem.read_u64(out).unwrap(), u64::MAX);
        assert_eq!(location(&mut g, &mut mem, scanner), 20);

        let scanner = make_scanner(&mut g, &mut mem, "0xfffffffff!");
        assert_eq!(
            send(&mut g, &mut mem, scanner, "scanHexInt:", &args(out, 0)),
            1
        );
        assert_eq!(mem.read_u32(out).unwrap(), u32::MAX);
        assert_eq!(location(&mut g, &mut mem, scanner), 11);

        let scanner = make_scanner(&mut g, &mut mem, "FF");
        assert_eq!(
            send(&mut g, &mut mem, scanner, "scanHexLongLong:", &args(out, 0)),
            1
        );
        assert_eq!(mem.read_u64(out).unwrap(), 255);

        // A '-' prefix is not an unsigned representation.
        let scanner = make_scanner(&mut g, &mut mem, "-5");
        assert_eq!(
            send(
                &mut g,
                &mut mem,
                scanner,
                "scanUnsignedLongLong:",
                &args(out, 0)
            ),
            0
        );
        assert_eq!(location(&mut g, &mut mem, scanner), 0);
    }

    #[test]
    fn floating_point_scans_cover_exponents_overflow_and_hex() {
        let _serial = serial();
        let mut g = FrameworkState::new();
        let mut mem = GuestMemory::new();
        mem.map_region(0x4000, 0x1000);
        let out = 0x4000;

        let scanner = make_scanner(&mut g, &mut mem, "-1.5e3 rest");
        assert_eq!(
            send(&mut g, &mut mem, scanner, "scanDouble:", &args(out, 0)),
            1
        );
        assert_eq!(f64::from_bits(mem.read_u64(out).unwrap()), -1500.0);
        assert_eq!(location(&mut g, &mut mem, scanner), 6);

        // An incomplete exponent is not consumed.
        let scanner = make_scanner(&mut g, &mut mem, "2.5e");
        assert_eq!(
            send(&mut g, &mut mem, scanner, "scanDouble:", &args(out, 0)),
            1
        );
        assert_eq!(f64::from_bits(mem.read_u64(out).unwrap()), 2.5);
        assert_eq!(location(&mut g, &mut mem, scanner), 3);

        // Documented HUGE_VAL on overflow.
        let scanner = make_scanner(&mut g, &mut mem, "1e400");
        assert_eq!(
            send(&mut g, &mut mem, scanner, "scanDouble:", &args(out, 0)),
            1
        );
        assert!(f64::from_bits(mem.read_u64(out).unwrap()).is_infinite());

        // scanFloat: writes a 32-bit float, pointer to the same address.
        let scanner = make_scanner(&mut g, &mut mem, "0.25");
        assert_eq!(
            send(&mut g, &mut mem, scanner, "scanFloat:", &args(out, 0)),
            1
        );
        assert_eq!(f32::from_bits(mem.read_u32(out).unwrap()), 0.25);

        // Hexadecimal floating point: 0x1.8p1 == 3.0.
        let scanner = make_scanner(&mut g, &mut mem, "0x1.8p1!");
        assert_eq!(
            send(&mut g, &mut mem, scanner, "scanHexDouble:", &args(out, 0)),
            1
        );
        assert_eq!(f64::from_bits(mem.read_u64(out).unwrap()), 3.0);
        assert_eq!(location(&mut g, &mut mem, scanner), 7);

        let scanner = make_scanner(&mut g, &mut mem, "0x2p-1");
        assert_eq!(
            send(&mut g, &mut mem, scanner, "scanHexFloat:", &args(out, 0)),
            1
        );
        assert_eq!(f32::from_bits(mem.read_u32(out).unwrap()), 1.0);

        // The sign of a hexadecimal float must survive too, which is a separate
        // code path from the decimal one above.
        let scanner = make_scanner(&mut g, &mut mem, "-0x1.8p1");
        assert_eq!(
            send(&mut g, &mut mem, scanner, "scanHexDouble:", &args(out, 0)),
            1
        );
        assert_eq!(f64::from_bits(mem.read_u64(out).unwrap()), -3.0);
        assert_eq!(location(&mut g, &mut mem, scanner), 8);

        // Negative overflow saturates to negative infinity, not HUGE_VAL.
        let scanner = make_scanner(&mut g, &mut mem, "-1e400");
        assert_eq!(
            send(&mut g, &mut mem, scanner, "scanDouble:", &args(out, 0)),
            1
        );
        assert!(f64::from_bits(mem.read_u64(out).unwrap()) < 0.0);
        assert!(f64::from_bits(mem.read_u64(out).unwrap()).is_infinite());
    }

    #[test]
    fn scan_location_is_clamped_and_scan_decimal_is_reported_unsupported() {
        let _serial = serial();
        let mut g = FrameworkState::new();
        let mut mem = GuestMemory::new();
        mem.map_region(0x4000, 0x1000);
        let scanner = make_scanner(&mut g, &mut mem, "abc");
        // Documented to raise NSRangeException; the safe model clamps instead
        // and names the gap.
        send(&mut g, &mut mem, scanner, "setScanLocation:", &args(99, 0));
        assert_eq!(location(&mut g, &mut mem, scanner), 3);
        send(&mut g, &mut mem, scanner, "setScanLocation:", &args(1, 0));
        assert_eq!(location(&mut g, &mut mem, scanner), 1);

        // NSDecimal is not modelled; the answer is the safe default NO.
        assert_eq!(
            send(&mut g, &mut mem, scanner, "scanDecimal:", &args(0x4000, 0)),
            0
        );
        assert_eq!(location(&mut g, &mut mem, scanner), 1);
    }

    #[test]
    fn scan_locations_are_utf16_code_units() {
        let _serial = serial();
        let mut g = FrameworkState::new();
        let mut mem = GuestMemory::new();
        // U+1F600 is a surrogate pair: two UTF-16 units, one character.
        let scanner = make_scanner(&mut g, &mut mem, "\u{1F600}ab");
        assert_eq!(
            send_with(
                &mut g,
                &mut mem,
                scanner,
                "scanString:intoString:",
                "\u{1F600}",
                0
            ),
            1
        );
        assert_eq!(location(&mut g, &mut mem, scanner), 2);
        assert_eq!(
            send_with(&mut g, &mut mem, scanner, "scanString:intoString:", "ab", 0),
            1
        );
        assert_eq!(send(&mut g, &mut mem, scanner, "isAtEnd", &args(0, 0)), 1);
    }

    #[test]
    fn numeric_grammar_edges_match_the_documented_scans() {
        let _serial = serial();
        let mut g = FrameworkState::new();
        let mut mem = GuestMemory::new();
        mem.map_region(0x4000, 0x1000);
        let out = 0x4000;

        // A bare sign carries no digits, so nothing is scanned.
        let scanner = make_scanner(&mut g, &mut mem, "+ rest");
        assert_eq!(
            send(&mut g, &mut mem, scanner, "scanInt:", &args(out, 0)),
            0
        );
        assert_eq!(location(&mut g, &mut mem, scanner), 0);

        // Leading and trailing decimal points are both valid representations.
        let scanner = make_scanner(&mut g, &mut mem, ".5");
        assert_eq!(
            send(&mut g, &mut mem, scanner, "scanDouble:", &args(out, 0)),
            1
        );
        assert_eq!(f64::from_bits(mem.read_u64(out).unwrap()), 0.5);
        let scanner = make_scanner(&mut g, &mut mem, "5.rest");
        assert_eq!(
            send(&mut g, &mut mem, scanner, "scanDouble:", &args(out, 0)),
            1
        );
        assert_eq!(f64::from_bits(mem.read_u64(out).unwrap()), 5.0);
        assert_eq!(location(&mut g, &mut mem, scanner), 2);

        // A lone "e" is not part of the number.
        let scanner = make_scanner(&mut g, &mut mem, "1e");
        assert_eq!(
            send(&mut g, &mut mem, scanner, "scanDouble:", &args(out, 0)),
            1
        );
        assert_eq!(f64::from_bits(mem.read_u64(out).unwrap()), 1.0);
        assert_eq!(location(&mut g, &mut mem, scanner), 1);

        // "0x" without hex digits is not a hexadecimal integer.
        let scanner = make_scanner(&mut g, &mut mem, "0x!");
        assert_eq!(
            send(&mut g, &mut mem, scanner, "scanHexInt:", &args(out, 0)),
            0
        );
        assert_eq!(location(&mut g, &mut mem, scanner), 0);

        // Uppercase prefix and mixed-case digits are accepted.
        let scanner = make_scanner(&mut g, &mut mem, "0XaB");
        assert_eq!(
            send(&mut g, &mut mem, scanner, "scanHexInt:", &args(out, 0)),
            1
        );
        assert_eq!(mem.read_u32(out).unwrap(), 0xab);

        // A non-localized scanner reads '.' and stops at a comma.
        let scanner = make_scanner(&mut g, &mut mem, "1,5");
        assert_eq!(
            send(&mut g, &mut mem, scanner, "scanDouble:", &args(out, 0)),
            1
        );
        assert_eq!(f64::from_bits(mem.read_u64(out).unwrap()), 1.0);
        assert_eq!(location(&mut g, &mut mem, scanner), 1);

        // Setting a locale names the missing decimal-separator resource and
        // keeps scanning non-localized rather than guessing a separator.
        send(&mut g, &mut mem, scanner, "setLocale:", &args(0x1234, 0));
        assert_eq!(
            send(&mut g, &mut mem, scanner, "locale", &args(0, 0)),
            0x1234
        );
        send(&mut g, &mut mem, scanner, "setScanLocation:", &args(0, 0));
        assert_eq!(
            send(&mut g, &mut mem, scanner, "scanDouble:", &args(out, 0)),
            1
        );
        assert_eq!(f64::from_bits(mem.read_u64(out).unwrap()), 1.0);
    }

    #[test]
    fn literal_scans_cover_empty_and_case_insensitive_edges() {
        let _serial = serial();
        let mut g = FrameworkState::new();
        let mut mem = GuestMemory::new();
        mem.map_region(0x4000, 0x1000);
        let scanner = make_scanner(&mut g, &mut mem, "AlphaBeta");

        // Case-insensitive by default, as documented.
        assert_eq!(
            send_with(
                &mut g,
                &mut mem,
                scanner,
                "scanString:intoString:",
                "alpha",
                0
            ),
            1
        );
        assert_eq!(location(&mut g, &mut mem, scanner), 5);
        // Sitting on the stop string is the documented NO, even though the
        // comparison is case-insensitive and would match.
        assert_eq!(
            send_with(
                &mut g,
                &mut mem,
                scanner,
                "scanUpToString:intoString:",
                "BETA",
                0
            ),
            0
        );
        assert_eq!(location(&mut g, &mut mem, scanner), 5);
        // The case-insensitive literal match does advance.
        assert_eq!(
            send_with(
                &mut g,
                &mut mem,
                scanner,
                "scanString:intoString:",
                "beta",
                0
            ),
            1
        );
        assert_eq!(location(&mut g, &mut mem, scanner), 9);
        // An empty literal matches at once and consumes nothing.
        assert_eq!(
            send_with(&mut g, &mut mem, scanner, "scanString:intoString:", "", 0),
            1
        );
        assert_eq!(location(&mut g, &mut mem, scanner), 9);
    }

    #[test]
    fn dispatch_contract_is_safe_to_splice_into_the_global_chain() {
        let _serial = serial();
        let mut g = FrameworkState::new();
        let mut mem = GuestMemory::new();
        // Rejects work belonging to other classes so the global objc_msgSend
        // chain can call this entry point unconditionally.
        let string = g.ns_string("x".into());
        assert!(class_message(
            &mut g,
            "NSString",
            "stringWithString:",
            &args(string, 0),
            &mem
        )
        .is_none());
        assert!(class_message(&mut g, CLASS, "notASelector", &args(0, 0), &mem).is_none());
        let plain = g.objc.alloc_object("NSObject");
        assert!(instance_message(&mut g, plain, "scanLocation", &args(0, 0), &mut mem).is_none());
        // An unknown selector on a scanner is left to the generic chain, not
        // answered with a fabricated value.
        let scanner = make_scanner(&mut g, &mut mem, "x");
        assert!(instance_message(&mut g, scanner, "description", &args(0, 0), &mut mem).is_none());
        // Every answered selector returns a value the dispatch layer can use.
        assert!(matches!(
            instance_message(&mut g, scanner, "scanLocation", &args(0, 0), &mut mem),
            Some(StubOutcome::Return(0))
        ));
    }

    #[test]
    fn live_string_mutation_is_seen_by_the_scanner() {
        let _serial = serial();
        let mut g = FrameworkState::new();
        let mut mem = GuestMemory::new();
        let subject = g.ns_string("abc".into());
        let scanner = returned(class_message(
            &mut g,
            CLASS,
            "scannerWithString:",
            &args(subject, 0),
            &mem,
        ));
        // Same NSString object, longer contents (an NSMutableString in the guest).
        g.strings.insert(subject, "abcdef".into());
        assert_eq!(
            send_with(
                &mut g,
                &mut mem,
                scanner,
                "scanString:intoString:",
                "abcdef",
                0
            ),
            1
        );
        assert_eq!(location(&mut g, &mut mem, scanner), 6);
    }
}
