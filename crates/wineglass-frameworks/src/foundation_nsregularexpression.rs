//! `NSRegularExpression`: ICU-compatible regular expressions for iOS guests.
//!
//! Guest code reaches regular expressions through `NSRegularExpression` (a
//! compiled pattern) and `NSTextCheckingResult` (one match: the whole match
//! plus capture ranges). Swift `NSRegularExpression`, `NSPredicate` string
//! comparisons and Objective-C `matchesInString:options:range:` all land in
//! the same call set.
//!
//! This module carries its own backtracking engine so the covered call set
//! behaves like the documented semantics rather than answering "unknown
//! selector": literals, `.`, character classes (ranges, Perl `\d \w \s`,
//! POSIX `[[:alpha:]]`), greedy and lazy quantifiers `* + ? {n} {n,} {n,m}`,
//! capture / non-capturing / named groups, alternation, `^ $ \A \z \Z`
//! anchors, `\b \B` word boundaries, back references, lookahead and
//! lookbehind, the `NSRegularExpressionOptions` that change matching
//! (case-insensitive, allow-comments-and-whitespace, ignore-metacharacters,
//! dot-matches-line-separators, anchors-match-lines, use-unix-line-separators,
//! use-unicode-word-boundaries) and the matching option that changes the
//! search (anchored). `NSRange` values are UTF-16 based, so results are
//! converted to and from UTF-16 offsets; a surrogate pair occupies two units.
//!
//! The search region follows ICU: a match may not extend past the requested
//! range, so `^` and `$` anchor at the region edges unless the caller asks for
//! transparent / non-anchoring bounds.
//!
//! Deliberate limits, each reported through [`note_missing`] as a ranked
//! missing-API line instead of silently guessing:
//! - `enumerateMatchesInString:options:range:usingBlock:` needs a guest block
//!   invocation the framework layer cannot perform from here.
//! - Posexisve quantifiers are treated as greedy, `\Q..\E` quoting, `\G`,
//!   `\p{...}` Unicode properties and named back references `\k<name>` are
//!   rejected as invalid patterns.
//! - A pattern that exceeds the backtracking step budget aborts the search
//!   (safe "no match") instead of running unbounded.
//! - `replaceMatchesInString:options:range:withTemplate:` mutates the stored
//!   `NSMutableString` contents; an immutable `NSString` receiver is refused.
//! - Invalid patterns return nil; the `NSError` out-parameter is not
//!   synthesised because no verified sequence of domain/code pairs exists here.
//! - Back references compare case-insensitively only when the reference
//!   itself was parsed under case-insensitive flags (scoped `(?i:...)` flags
//!   otherwise apply per node, as ICU documents).

use super::FrameworkState;
use std::cell::Cell;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use wineglass_runtime::stubs::StubOutcome;

/// `NSNotFound`: NSUInteger max for an unmatched range.
const NS_NOT_FOUND: u64 = i64::MAX as u64;

/// `NSTextCheckingTypeRegularExpression`.
const TEXT_CHECKING_TYPE_REGULAR_EXPRESSION: u64 = 1 << 10;

const OPT_CASE_INSENSITIVE: u64 = 1;
const OPT_ALLOW_COMMENTS_AND_WHITESPACE: u64 = 2;
const OPT_IGNORE_METACHARACTERS: u64 = 4;
const OPT_DOT_MATCHES_LINE_SEPARATORS: u64 = 8;
const OPT_ANCHORS_MATCH_LINES: u64 = 16;
const OPT_USE_UNIX_LINE_SEPARATORS: u64 = 32;
const OPT_USE_UNICODE_WORD_BOUNDARIES: u64 = 64;

const MATCH_REPORT_PROGRESS: u64 = 1;
const MATCH_REPORT_COMPLETION: u64 = 2;
const MATCH_ANCHORED: u64 = 4;
const MATCH_WITH_TRANSPARENT_BOUNDS: u64 = 8;
const MATCH_WITHOUT_ANCHORING_BOUNDS: u64 = 16;

/// Patterns longer than this are rejected; no real game builds one this big.
const MAX_PATTERN_CHARS: usize = 65_536;
/// Compiled program ceiling so a `{n,m}` expansion cannot exhaust memory.
const MAX_PROGRAM_INSTS: usize = 20_000;
/// Repetition counts above this are rejected at parse time.
const MAX_REPEAT: u32 = 1_000;
/// Backtracking budget per search; exhaustion answers "no match" and logs.
const STEP_LIMIT: u32 = 200_000;
/// Recursion ceiling so a pathological pattern cannot overflow the stack.
const DEPTH_LIMIT: u32 = 4_096;

// ---------------------------------------------------------------------------
// Missing-API accounting
// ---------------------------------------------------------------------------

struct MissingItem {
    name: String,
    reason: &'static str,
    calls: u64,
    impact: u64,
}

static MISSING: OnceLock<Mutex<Vec<MissingItem>>> = OnceLock::new();

fn missing_log() -> &'static Mutex<Vec<MissingItem>> {
    MISSING.get_or_init(|| Mutex::new(Vec::new()))
}

/// Record one unsupported path and log its rank once, so a ranked
/// missing-API line names the most-called gap first.
fn note_missing(name: &str, reason: &'static str) {
    let mut entries = missing_log().lock().unwrap_or_else(|p| p.into_inner());
    let calls = match entries.iter_mut().find(|e| e.name == name) {
        Some(item) => {
            item.calls += 1;
            item.impact += 1;
            item.calls
        }
        None => {
            entries.push(MissingItem {
                name: name.to_string(),
                reason,
                calls: 1,
                impact: 1,
            });
            1
        }
    };
    // Log when the gap is first seen and then at each doubling of its call
    // count, so a hot path shows its weight without flooding the console.
    if !calls.is_power_of_two() {
        return;
    }
    let mut ranked: Vec<&MissingItem> = entries.iter().collect();
    ranked.sort_by(|a, b| b.impact.cmp(&a.impact).then(a.name.cmp(&b.name)));
    let total = ranked.len();
    let rank = ranked.iter().position(|e| e.name == name).unwrap_or(0) + 1;
    eprintln!(
        "[wineglass:missing-api] rank={rank}/{total} calls={calls} api={name} reason={reason}"
    );
}

/// Ranked snapshot of the unsupported paths this module has seen, most
/// impactful first. Used by tests and by the session logger on request.
pub(crate) fn missing_api_ranked() -> Vec<(String, u64, &'static str)> {
    let entries = missing_log().lock().unwrap_or_else(|p| p.into_inner());
    let mut ranked: Vec<&MissingItem> = entries.iter().collect();
    ranked.sort_by(|a, b| {
        b.impact
            .cmp(&a.impact)
            .then(b.calls.cmp(&a.calls))
            .then(a.name.cmp(&b.name))
    });
    ranked
        .into_iter()
        .map(|e| (e.name.clone(), e.calls, e.reason))
        .collect()
}

fn note_pattern_feature(feature: &str) {
    let name = format!("NSRegularExpression pattern feature {feature}");
    note_missing(&name, "pattern-feature-unsupported");
}

// ---------------------------------------------------------------------------
// Pattern representation
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Flags {
    icase: bool,
    /// `x`: strip whitespace and `#` comments outside character classes.
    extended: bool,
    dotall: bool,
    multiline: bool,
    unicode_words: bool,
    unix_lines: bool,
}

impl Flags {
    fn from_options(options: u64) -> Self {
        Self {
            icase: options & OPT_CASE_INSENSITIVE != 0,
            extended: options & OPT_ALLOW_COMMENTS_AND_WHITESPACE != 0,
            dotall: options & OPT_DOT_MATCHES_LINE_SEPARATORS != 0,
            multiline: options & OPT_ANCHORS_MATCH_LINES != 0,
            unicode_words: options & OPT_USE_UNICODE_WORD_BOUNDARIES != 0,
            unix_lines: options & OPT_USE_UNIX_LINE_SEPARATORS != 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Perl {
    Digit,
    Word,
    Space,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Posix {
    Alpha,
    Alnum,
    Digit,
    Space,
    Upper,
    Lower,
    Punct,
    XDigit,
    Word,
    Blank,
}

fn posix_class(name: &str) -> Option<Posix> {
    Some(match name {
        "alpha" => Posix::Alpha,
        "alnum" => Posix::Alnum,
        "digit" => Posix::Digit,
        "space" => Posix::Space,
        "upper" => Posix::Upper,
        "lower" => Posix::Lower,
        "punct" => Posix::Punct,
        "xdigit" => Posix::XDigit,
        "word" => Posix::Word,
        "blank" => Posix::Blank,
        _ => return None,
    })
}

/// The Unicode property classes this engine understands. Each variant maps to
/// a predicate the standard library exposes exactly, except where noted.
#[derive(Clone, Copy, Debug)]
enum Prop {
    /// `\p{L}`. `char::is_alphabetic` is the Alphabetic property, a small
    /// superset of L (it also contains Nl and Other_Alphabetic marks).
    Letter,
    /// `\p{Lu}`; `is_uppercase` is the Uppercase property, a small superset.
    Uppercase,
    /// `\p{Ll}`; `is_lowercase` is the Lowercase property, a small superset.
    Lowercase,
    /// `\p{N}` and `\p{Nd}`; `is_numeric` is exactly N (Nd, Nl, No), so Nd
    /// over-matches Nl/No the same way `\d` does.
    Number,
    /// `\p{Zs}` and `\p{Z}`, enumerated exactly below.
    SpaceSeparator,
    /// `\p{Alphabetic}`, exactly `char::is_alphabetic`.
    Alphabetic,
    /// `\p{White_Space}`, exactly `char::is_whitespace`.
    WhiteSpace,
}

fn property_by_name(name: &str) -> Option<Prop> {
    Some(match name {
        "L" | "Letter" => Prop::Letter,
        "Lu" | "Uppercase_Letter" => Prop::Uppercase,
        "Ll" | "Lowercase_Letter" => Prop::Lowercase,
        "N" | "Nd" | "Number" | "Decimal_Number" => Prop::Number,
        "Z" | "Zs" | "Separator" | "Space_Separator" => Prop::SpaceSeparator,
        "Alphabetic" | "Alpha" => Prop::Alphabetic,
        "White_Space" => Prop::WhiteSpace,
        _ => return None,
    })
}

/// The seventeen Zs characters, listed so `\p{Zs}` does not have to pretend
/// that line separators are spaces.
fn is_zs(c: char) -> bool {
    matches!(
        c,
        ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}'
    )
}

fn prop_matches(prop: Prop, c: char) -> bool {
    match prop {
        Prop::Letter | Prop::Alphabetic => c.is_alphabetic(),
        Prop::Uppercase => c.is_uppercase(),
        Prop::Lowercase => c.is_lowercase(),
        Prop::Number => c.is_numeric(),
        Prop::SpaceSeparator => is_zs(c),
        Prop::WhiteSpace => c.is_whitespace(),
    }
}

#[derive(Clone, Debug)]
enum ClassItem {
    Range(char, char),
    Perl(Perl, bool),
    Posix(Posix),
    Prop(Prop, bool),
}

#[derive(Clone, Debug)]
struct CharClass {
    negated: bool,
    icase: bool,
    items: Vec<ClassItem>,
}

fn fold(c: char, icase: bool) -> char {
    if icase {
        c.to_lowercase().next().unwrap_or(c)
    } else {
        c
    }
}

fn char_eq(a: char, b: char, icase: bool) -> bool {
    if icase {
        fold(a, true) == fold(b, true)
    } else {
        a == b
    }
}

/// `\d` matches Unicode category Nd. The standard library has no direct Nd
/// test, so `is_numeric` (Nd plus the rarer Nl/No) is the closest bound.
fn is_decimal_digit(c: char) -> bool {
    c.is_numeric()
}

/// `\w` is the Unicode word-character set (letters plus decimal digits),
/// conventionally including `_`. Apple documents [\p{Ll}\p{Lu}\p{Lt}\p{Lo}\p{Nd}];
/// ICU also counts connector punctuation such as `_`, so both readings agree
/// on the characters games use.
fn is_word(c: char, _unicode_boundaries: bool) -> bool {
    c.is_alphabetic() || c.is_numeric() || c == '_'
}

/// `\s` is [\t\n\f\r\p{Z}] per Apple's table, so the Unicode space
/// separators count but vertical tab and NEL do not.
fn is_space(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\u{c}' | '\r' | '\u{2028}' | '\u{2029}') || is_zs(c)
}

fn is_line_terminator(c: char, unix_lines: bool) -> bool {
    if unix_lines {
        c == '\n'
    } else {
        matches!(c, '\n' | '\r' | '\u{85}' | '\u{2028}' | '\u{2029}')
    }
}

fn class_matches(class: &CharClass, c: char, unicode_words: bool) -> bool {
    let hit = class.items.iter().any(|item| match item {
        ClassItem::Range(a, b) => {
            if class.icase {
                let f = fold(c, true);
                let (fa, fb) = (fold(*a, true), fold(*b, true));
                if fa <= fb {
                    fa <= f && f <= fb
                } else {
                    // A range whose folded bounds cross (e.g. A-z) keeps the
                    // raw comparison as well so nothing silently disappears.
                    (*a <= c && c <= *b) || (fa <= f && f <= fb)
                }
            } else {
                *a <= c && c <= *b
            }
        }
        ClassItem::Perl(perl, negated) => {
            let base = match perl {
                Perl::Digit => is_decimal_digit(c),
                Perl::Word => is_word(c, unicode_words),
                Perl::Space => is_space(c),
            };
            base != *negated
        }
        ClassItem::Prop(prop, negated) => prop_matches(*prop, c) != *negated,
        ClassItem::Posix(p) => match p {
            Posix::Alpha => c.is_ascii_alphabetic(),
            Posix::Alnum => c.is_ascii_alphanumeric(),
            Posix::Digit => c.is_ascii_digit(),
            Posix::Space => matches!(c, ' ' | '\t' | '\n' | '\x0b' | '\x0c' | '\r'),
            Posix::Upper => c.is_ascii_uppercase(),
            Posix::Lower => c.is_ascii_lowercase(),
            Posix::Punct => c.is_ascii_punctuation(),
            Posix::XDigit => c.is_ascii_hexdigit(),
            Posix::Word => c.is_ascii_alphanumeric() || c == '_',
            Posix::Blank => c == ' ' || c == '\t',
        },
    });
    hit != class.negated
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AssertKind {
    StartText,
    EndText,
    EndTextZ,
    StartLine,
    EndLine,
    WordBoundary,
    NotWordBoundary,
}

#[derive(Clone, Copy, Debug)]
enum SimpleItem {
    Char { ch: char, icase: bool },
    Any { dotall: bool },
    Class(usize),
}

#[derive(Clone, Debug)]
enum Inst {
    Char {
        ch: char,
        icase: bool,
    },
    Any {
        dotall: bool,
    },
    Class(usize),
    Greedy {
        item: SimpleItem,
        min: u32,
        max: u32,
        greedy: bool,
        atomic: bool,
    },
    Split(usize, usize),
    Jmp(usize),
    Save(usize),
    Assert(AssertKind),
    Backref {
        group: usize,
        icase: bool,
    },
    Look {
        program: usize,
        negated: bool,
        behind: bool,
        /// Longest text a look-behind can cover; bounds the backward scan.
        behind_max: usize,
    },
    Match,
}

#[derive(Debug)]
enum Node {
    Empty,
    Char {
        ch: char,
        icase: bool,
    },
    Any {
        dotall: bool,
    },
    Class(CharClass),
    Seq(Vec<Node>),
    Alt(Vec<Node>),
    Repeat {
        node: Box<Node>,
        min: u32,
        max: Option<u32>,
        greedy: bool,
        /// Possessive (`*+`, `++`, `?+`, `{n,m}+`): never retry with a
        /// shorter run, so no alternative after it is reconsidered.
        atomic: bool,
    },
    Group {
        index: Option<usize>,
        node: Box<Node>,
    },
    Assert(AssertKind),
    Backref {
        group: usize,
        icase: bool,
    },
    Look {
        node: Box<Node>,
        negated: bool,
        behind: bool,
    },
}

// ---------------------------------------------------------------------------
// Parser
// ---------------------------------------------------------------------------

/// Strip whitespace and `#` comments outside character classes, for
/// `NSRegularExpressionAllowCommentsAndWhitespace`. Escaped characters and
/// class contents are preserved.
fn strip_extended(src: &[char]) -> Vec<char> {
    let mut out = Vec::with_capacity(src.len());
    let mut i = 0;
    let mut in_class = false;
    while i < src.len() {
        let c = src[i];
        if c == '\\' && i + 1 < src.len() {
            out.push(c);
            out.push(src[i + 1]);
            i += 2;
            continue;
        }
        if in_class {
            if c == ']' {
                in_class = false;
            }
            out.push(c);
            i += 1;
            continue;
        }
        if c == '[' {
            in_class = true;
            out.push(c);
            i += 1;
            continue;
        }
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if c == '#' {
            while i < src.len() && src[i] != '\n' {
                i += 1;
            }
            continue;
        }
        out.push(c);
        i += 1;
    }
    out
}

struct Parser {
    p: Vec<char>,
    i: usize,
    flags: Flags,
    groups: usize,
}

impl Parser {
    fn new(p: Vec<char>, flags: Flags) -> Self {
        Self {
            p,
            i: 0,
            flags,
            groups: 0,
        }
    }

    fn peek(&self) -> Option<char> {
        self.p.get(self.i).copied()
    }

    fn peek_at(&self, n: usize) -> Option<char> {
        self.p.get(self.i + n).copied()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek();
        if c.is_some() {
            self.i += 1;
        }
        c
    }

    fn expect(&mut self, want: char) -> Result<(), String> {
        match self.bump() {
            Some(c) if c == want => Ok(()),
            Some(c) => Err(format!("expected {want:?} but found {c:?}")),
            None => Err(format!("expected {want:?} but pattern ended")),
        }
    }

    /// Skip whitespace and `#` comments when the `x` flag is active, so an
    /// inline `(?x)` behaves like the option. Callers use it at token
    /// boundaries only, so escaped spaces stay literal.
    fn skip_ignorable(&mut self) {
        if !self.flags.extended {
            return;
        }
        loop {
            match self.peek() {
                Some(c) if c.is_whitespace() => {
                    self.i += 1;
                }
                Some('#') => {
                    while let Some(c) = self.peek() {
                        self.i += 1;
                        if c == '\n' {
                            break;
                        }
                    }
                }
                _ => return,
            }
        }
    }

    fn parse(&mut self) -> Result<Node, String> {
        let node = self.parse_alt()?;
        match self.peek() {
            None => Ok(node),
            Some(c) => Err(format!("unexpected {c:?} at offset {}", self.i)),
        }
    }

    fn parse_alt(&mut self) -> Result<Node, String> {
        let mut branches = vec![self.parse_seq()?];
        while self.peek() == Some('|') {
            self.i += 1;
            branches.push(self.parse_seq()?);
        }
        Ok(if branches.len() == 1 {
            branches.remove(0)
        } else {
            Node::Alt(branches)
        })
    }

    fn parse_seq(&mut self) -> Result<Node, String> {
        let mut items = Vec::new();
        loop {
            self.skip_ignorable();
            match self.peek() {
                None | Some('|') | Some(')') => break,
                _ => {}
            }
            let atom = self.parse_atom()?;
            items.push(self.parse_quantified(atom)?);
        }
        Ok(match items.len() {
            0 => Node::Empty,
            1 => items.remove(0),
            _ => Node::Seq(items),
        })
    }

    fn parse_quantified(&mut self, atom: Node) -> Result<Node, String> {
        let mut atom = atom;
        loop {
            self.skip_ignorable();
            let (min, max) = match self.peek() {
                Some('*') => {
                    self.i += 1;
                    (0, None)
                }
                Some('+') => {
                    self.i += 1;
                    (1, None)
                }
                Some('?') => {
                    self.i += 1;
                    (0, Some(1))
                }
                Some('{') => match self.try_braces()? {
                    Some(bounds) => bounds,
                    None => break,
                },
                _ => break,
            };
            let mut greedy = true;
            let mut atomic = false;
            match self.peek() {
                Some('?') => {
                    self.i += 1;
                    greedy = false;
                }
                Some('+') => {
                    self.i += 1;
                    atomic = true;
                }
                _ => {}
            }
            atom = Node::Repeat {
                node: Box::new(atom),
                min,
                max,
                greedy,
                atomic,
            };
        }
        Ok(atom)
    }

    fn try_braces(&mut self) -> Result<Option<(u32, Option<u32>)>, String> {
        let save = self.i;
        self.i += 1; // '{'
        let mut min_text = String::new();
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() {
                min_text.push(c);
                self.i += 1;
            } else {
                break;
            }
        }
        if min_text.is_empty() {
            self.i = save;
            return Ok(None);
        }
        let min: u32 = min_text
            .parse()
            .map_err(|_| "count too large".to_string())?;
        if min > MAX_REPEAT {
            return Err(format!("repetition count {min} exceeds {MAX_REPEAT}"));
        }
        let max = match self.peek() {
            Some('}') => {
                self.i += 1;
                Some(min)
            }
            Some(',') => {
                self.i += 1;
                let mut max_text = String::new();
                while let Some(c) = self.peek() {
                    if c.is_ascii_digit() {
                        max_text.push(c);
                        self.i += 1;
                    } else {
                        break;
                    }
                }
                if self.peek() != Some('}') {
                    return Err("unterminated repetition bounds".into());
                }
                self.i += 1;
                if max_text.is_empty() {
                    None
                } else {
                    let max: u32 = max_text
                        .parse()
                        .map_err(|_| "count too large".to_string())?;
                    if max > MAX_REPEAT {
                        return Err(format!("repetition count {max} exceeds {MAX_REPEAT}"));
                    }
                    Some(max)
                }
            }
            _ => return Err("unterminated repetition bounds".into()),
        };
        if let Some(max) = max {
            if max < min {
                return Err("repetition bounds out of order".into());
            }
        }
        Ok(Some((min, max)))
    }

    fn parse_atom(&mut self) -> Result<Node, String> {
        let c = match self.peek() {
            Some(c) => c,
            None => return Ok(Node::Empty),
        };
        match c {
            '(' => self.parse_group(),
            '[' => self.parse_class(),
            '.' => {
                self.i += 1;
                Ok(Node::Any {
                    dotall: self.flags.dotall,
                })
            }
            '^' => {
                self.i += 1;
                Ok(Node::Assert(if self.flags.multiline {
                    AssertKind::StartLine
                } else {
                    AssertKind::StartText
                }))
            }
            '$' => {
                self.i += 1;
                Ok(Node::Assert(if self.flags.multiline {
                    AssertKind::EndLine
                } else {
                    AssertKind::EndText
                }))
            }
            '\\' => {
                self.i += 1;
                self.parse_escape()
            }
            '*' | '+' | '?' => Err(format!("nothing to repeat at offset {}", self.i)),
            ')' => Err("unmatched ')'".into()),
            _ => {
                self.i += 1;
                Ok(Node::Char {
                    ch: c,
                    icase: self.flags.icase,
                })
            }
        }
    }

    fn parse_group(&mut self) -> Result<Node, String> {
        self.i += 1; // '('
        if self.peek() == Some('?') {
            self.i += 1;
            return match self.peek() {
                Some(':') => {
                    self.i += 1;
                    let node = self.parse_alt()?;
                    self.expect(')')?;
                    Ok(Node::Group {
                        index: None,
                        node: Box::new(node),
                    })
                }
                Some('=') => {
                    self.i += 1;
                    let node = self.parse_alt()?;
                    self.expect(')')?;
                    Ok(Node::Look {
                        node: Box::new(node),
                        negated: false,
                        behind: false,
                    })
                }
                Some('!') => {
                    self.i += 1;
                    let node = self.parse_alt()?;
                    self.expect(')')?;
                    Ok(Node::Look {
                        node: Box::new(node),
                        negated: true,
                        behind: false,
                    })
                }
                Some('<') => {
                    self.i += 1;
                    match self.peek() {
                        Some('=') => {
                            self.i += 1;
                            let node = self.parse_alt()?;
                            self.expect(')')?;
                            Ok(Node::Look {
                                node: Box::new(node),
                                negated: false,
                                behind: true,
                            })
                        }
                        Some('!') => {
                            self.i += 1;
                            let node = self.parse_alt()?;
                            self.expect(')')?;
                            Ok(Node::Look {
                                node: Box::new(node),
                                negated: true,
                                behind: true,
                            })
                        }
                        _ => {
                            let mut name = String::new();
                            while let Some(c) = self.peek() {
                                if c == '>' {
                                    break;
                                }
                                name.push(c);
                                self.i += 1;
                            }
                            if name.is_empty() || self.peek() != Some('>') {
                                return Err("unterminated group name".into());
                            }
                            self.i += 1;
                            self.groups += 1;
                            let index = self.groups;
                            let node = self.parse_alt()?;
                            self.expect(')')?;
                            Ok(Node::Group {
                                index: Some(index),
                                node: Box::new(node),
                            })
                        }
                    }
                }
                Some('#') => {
                    // Free-format comment: `(?# ... )` up to the closing paren.
                    self.i += 1;
                    loop {
                        match self.bump() {
                            Some(')') => break,
                            Some(_) => {}
                            None => return Err("unterminated (?# comment".into()),
                        }
                    }
                    Ok(Node::Empty)
                }
                Some('>') => {
                    note_pattern_feature("atomic group (?>...)");
                    Err("atomic groups are not supported".into())
                }
                Some(c) if matches!(c, 'i' | 's' | 'm' | 'x' | 'w' | 'u' | 'U' | 'd' | '-') => {
                    self.parse_inline_flags()
                }
                Some(c) => Err(format!("unsupported group prefix '(?{c}'")),
                None => Err("unterminated group".into()),
            };
        }
        self.groups += 1;
        let index = self.groups;
        let node = self.parse_alt()?;
        self.expect(')')?;
        Ok(Node::Group {
            index: Some(index),
            node: Box::new(node),
        })
    }

    fn parse_inline_flags(&mut self) -> Result<Node, String> {
        let saved = self.flags;
        let mut on = true;
        loop {
            match self.peek() {
                Some('-') => {
                    self.i += 1;
                    on = false;
                }
                Some('i') => {
                    self.i += 1;
                    self.flags.icase = on;
                }
                Some('s') => {
                    self.i += 1;
                    self.flags.dotall = on;
                }
                Some('m') => {
                    self.i += 1;
                    self.flags.multiline = on;
                }
                Some('x') => {
                    self.i += 1;
                    self.flags.extended = on;
                }
                Some('w') => {
                    self.i += 1;
                    self.flags.unicode_words = on;
                }
                Some('u') | Some('U') | Some('d') => {
                    self.i += 1;
                    note_pattern_feature("inline Unicode flag");
                }
                Some(':') => {
                    self.i += 1;
                    let node = self.parse_alt()?;
                    self.expect(')')?;
                    self.flags = saved;
                    return Ok(Node::Group {
                        index: None,
                        node: Box::new(node),
                    });
                }
                Some(')') => {
                    self.i += 1;
                    return Ok(Node::Empty);
                }
                Some(c) => return Err(format!("unsupported inline flag {c:?}")),
                None => return Err("unterminated inline flags".into()),
            }
        }
    }

    fn parse_escape(&mut self) -> Result<Node, String> {
        let c = self.bump().ok_or("trailing backslash")?;
        match c {
            'd' => Ok(Node::Class(self.perl_class(Perl::Digit, false))),
            'D' => Ok(Node::Class(self.perl_class(Perl::Digit, true))),
            'w' => Ok(Node::Class(self.perl_class(Perl::Word, false))),
            'W' => Ok(Node::Class(self.perl_class(Perl::Word, true))),
            's' => Ok(Node::Class(self.perl_class(Perl::Space, false))),
            'S' => Ok(Node::Class(self.perl_class(Perl::Space, true))),
            'b' => Ok(Node::Assert(AssertKind::WordBoundary)),
            'B' => Ok(Node::Assert(AssertKind::NotWordBoundary)),
            'A' => Ok(Node::Assert(AssertKind::StartText)),
            'z' => Ok(Node::Assert(AssertKind::EndText)),
            'Z' => Ok(Node::Assert(AssertKind::EndTextZ)),
            'G' => {
                note_pattern_feature("\\G match-position anchor");
                Err("\\G is not supported".into())
            }
            'Q' => {
                note_pattern_feature("\\Q..\\E quoting");
                Err("\\Q..\\E quoting is not supported".into())
            }
            'E' => Err("\\E without \\Q".into()),
            'X' => {
                note_pattern_feature("grapheme cluster \\X");
                Err("grapheme cluster \\X is not supported".into())
            }
            'N' => {
                note_pattern_feature("named character \\N{...}");
                Err("named characters \\N{...} are not supported".into())
            }
            'p' | 'P' => {
                let negated = c == 'P';
                let icase = self.flags.icase;
                let item = self.property_item(negated)?;
                Ok(Node::Class(CharClass {
                    negated: false,
                    icase,
                    items: vec![item],
                }))
            }
            'k' => {
                note_pattern_feature("named back reference \\k<name>");
                Err("named back references are not supported".into())
            }
            '1'..='9' => {
                let mut n = (c as u8 - b'0') as usize;
                while let Some(d @ '0'..='9') = self.peek() {
                    let candidate = n * 10 + (d as u8 - b'0') as usize;
                    if candidate > self.groups {
                        break;
                    }
                    n = candidate;
                    self.i += 1;
                }
                if n > self.groups {
                    return Err(format!("back reference to unknown group {n}"));
                }
                Ok(Node::Backref {
                    group: n,
                    icase: self.flags.icase,
                })
            }
            other => {
                let ch = self.escape_char(other)?;
                Ok(Node::Char {
                    ch,
                    icase: self.flags.icase,
                })
            }
        }
    }

    fn escape_char(&mut self, c: char) -> Result<char, String> {
        Ok(match c {
            'n' => '\n',
            't' => '\t',
            'r' => '\r',
            'f' => '\x0c',
            'v' => '\x0b',
            'a' => '\x07',
            'e' => '\x1b',
            // `\0ooo`: one to three octal digits, leading zero required,
            // maximum \0377 per Apple's table.
            '0' => {
                let mut value = 0u32;
                let mut digits = 0;
                while digits < 3 {
                    match self.peek().and_then(|d| d.to_digit(8)) {
                        Some(v) => {
                            value = value * 8 + v;
                            self.i += 1;
                            digits += 1;
                        }
                        None => break,
                    }
                }
                if value > 0o377 {
                    return Err("octal escape above 0377".into());
                }
                char::from_u32(value).ok_or_else(|| "bad octal escape".to_string())?
            }
            'x' => self.escape_hex()?,
            'U' => {
                let mut value = 0u32;
                for _ in 0..8 {
                    let d = self.bump().ok_or("truncated \\U escape")?;
                    let v = d.to_digit(16).ok_or("bad \\U escape")?;
                    value = value.saturating_mul(16).saturating_add(v);
                }
                char::from_u32(value).ok_or_else(|| "bad \\U value".to_string())?
            }
            'c' => {
                let control = self.bump().ok_or("truncated \\c escape")?;
                let value = (control as u32) & 0x1f;
                char::from_u32(value).ok_or_else(|| "bad \\c value".to_string())?
            }
            'u' => {
                let mut value = 0u32;
                for _ in 0..4 {
                    let d = self.bump().ok_or("truncated \\u escape")?;
                    let v = d.to_digit(16).ok_or("bad \\u escape")?;
                    value = value * 16 + v;
                }
                char::from_u32(value).ok_or_else(|| "bad \\u value".to_string())?
            }
            other => other,
        })
    }

    fn escape_hex(&mut self) -> Result<char, String> {
        if self.peek() == Some('{') {
            self.i += 1;
            let mut value = 0u32;
            let mut any = false;
            loop {
                match self.peek() {
                    Some('}') => {
                        self.i += 1;
                        break;
                    }
                    Some(d) => {
                        let v = d.to_digit(16).ok_or("bad \\x{...} escape")?;
                        value = value.saturating_mul(16).saturating_add(v);
                        if value > 0x10ffff {
                            return Err("\\x{...} out of range".into());
                        }
                        self.i += 1;
                        any = true;
                    }
                    None => return Err("unterminated \\x{...}".into()),
                }
            }
            if !any {
                return Err("empty \\x{}".into());
            }
            return char::from_u32(value).ok_or_else(|| "bad \\x{...} value".to_string());
        }
        let mut value = 0u32;
        let mut digits = 0;
        while digits < 2 {
            match self.peek() {
                Some(d) => match d.to_digit(16) {
                    Some(v) => {
                        value = value * 16 + v;
                        self.i += 1;
                        digits += 1;
                    }
                    None => break,
                },
                None => break,
            }
        }
        if digits == 0 {
            return Err("bad \\x escape".into());
        }
        char::from_u32(value).ok_or_else(|| "bad \\x value".to_string())
    }

    fn perl_class(&self, perl: Perl, negated: bool) -> CharClass {
        CharClass {
            negated: false,
            icase: self.flags.icase,
            items: vec![ClassItem::Perl(perl, negated)],
        }
    }

    /// Parses the `{Name}` (or bare single-letter) part of `\p{...}`.
    fn parse_property_name(&mut self) -> Result<String, String> {
        if self.peek() == Some('{') {
            self.i += 1;
            let mut name = String::new();
            loop {
                match self.bump() {
                    Some('}') => break,
                    Some(ch)
                        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '=' || ch == ':' =>
                    {
                        name.push(ch)
                    }
                    Some(ch) => return Err(format!("unexpected {ch:?} in a property name")),
                    None => return Err("unterminated Unicode property name".into()),
                }
            }
            Ok(name)
        } else {
            let c = self.bump().ok_or("trailing \\p")?;
            Ok(c.to_string())
        }
    }

    fn property_item(&mut self, negated: bool) -> Result<ClassItem, String> {
        let name = self.parse_property_name()?;
        // `gc=Lu` and `gc:Lu` name the same general category as `Lu`.
        let key = name.rsplit(['=', ':']).next().unwrap_or(&name).trim();
        match property_by_name(key) {
            Some(prop) => Ok(ClassItem::Prop(prop, negated)),
            None => {
                note_pattern_feature(&format!("Unicode property class \\p{{{name}}}"));
                Err(format!("unsupported Unicode property {name:?}"))
            }
        }
    }

    fn parse_class(&mut self) -> Result<Node, String> {
        self.i += 1; // '['
        let negated = if self.peek() == Some('^') {
            self.i += 1;
            true
        } else {
            false
        };
        let icase = self.flags.icase;
        let mut items = Vec::new();
        let mut first = true;
        loop {
            let c = self.bump().ok_or("unterminated character class")?;
            if c == ']' && !first {
                break;
            }
            first = false;
            if c == '[' && self.peek() == Some(':') {
                let save = self.i;
                self.i += 1;
                let mut name = String::new();
                let mut closed = false;
                while let Some(ch) = self.peek() {
                    if ch == ':' && self.peek_at(1) == Some(']') {
                        self.i += 2;
                        closed = true;
                        break;
                    }
                    name.push(ch);
                    self.i += 1;
                }
                if closed {
                    match posix_class(&name) {
                        Some(p) => {
                            items.push(ClassItem::Posix(p));
                            continue;
                        }
                        None => {
                            note_pattern_feature("unknown POSIX class");
                            return Err(format!("unknown POSIX class {name:?}"));
                        }
                    }
                }
                self.i = save;
                items.push(ClassItem::Range('[', '['));
                continue;
            }
            let start = if c == '\\' {
                let esc = self.bump().ok_or("trailing backslash in class")?;
                match esc {
                    'd' => {
                        items.push(ClassItem::Perl(Perl::Digit, false));
                        continue;
                    }
                    'D' => {
                        items.push(ClassItem::Perl(Perl::Digit, true));
                        continue;
                    }
                    'w' => {
                        items.push(ClassItem::Perl(Perl::Word, false));
                        continue;
                    }
                    'W' => {
                        items.push(ClassItem::Perl(Perl::Word, true));
                        continue;
                    }
                    's' => {
                        items.push(ClassItem::Perl(Perl::Space, false));
                        continue;
                    }
                    'S' => {
                        items.push(ClassItem::Perl(Perl::Space, true));
                        continue;
                    }
                    'b' => {
                        items.push(ClassItem::Range('\u{8}', '\u{8}'));
                        continue;
                    }
                    'p' | 'P' => {
                        items.push(self.property_item(esc == 'P')?);
                        continue;
                    }
                    other => self.escape_char(other)?,
                }
            } else {
                c
            };
            if self.peek() == Some('-') {
                if let Some(next) = self.peek_at(1) {
                    if next != ']' {
                        self.i += 1; // '-'
                        let mut end = self.bump().ok_or("unterminated class range")?;
                        if end == '\\' {
                            let e = self.bump().ok_or("unterminated class range")?;
                            end = self.escape_char(e)?;
                        }
                        if end < start {
                            return Err("class range bounds out of order".into());
                        }
                        items.push(ClassItem::Range(start, end));
                        continue;
                    }
                }
            }
            items.push(ClassItem::Range(start, start));
        }
        Ok(Node::Class(CharClass {
            negated,
            icase,
            items,
        }))
    }
}

/// Longest text a node can consume, or `None` when unbounded. Used to enforce
/// Apple's rule that a look-behind length must be bounded and to limit the
/// backward scan.
fn max_len(node: &Node) -> Option<usize> {
    match node {
        Node::Empty => Some(0),
        Node::Char { .. } | Node::Any { .. } | Node::Class(_) => Some(1),
        Node::Assert(_) | Node::Look { .. } => Some(0),
        Node::Backref { .. } => None,
        Node::Group { node, .. } => max_len(node),
        Node::Seq(items) => {
            let mut total = 0usize;
            for item in items {
                total = total.checked_add(max_len(item)?)?;
            }
            Some(total)
        }
        Node::Alt(branches) => {
            let mut longest = 0usize;
            for branch in branches {
                longest = longest.max(max_len(branch)?);
            }
            Some(longest)
        }
        Node::Repeat { node, max, .. } => {
            // An unbounded repeat has no maximum length at all.
            let max = (*max)?;
            max_len(node)?.checked_mul(max as usize)
        }
    }
}

// ---------------------------------------------------------------------------
// Compiler
// ---------------------------------------------------------------------------

struct ProgramBuilder {
    classes: std::cell::RefCell<Vec<CharClass>>,
    programs: std::cell::RefCell<Vec<Vec<Inst>>>,
}

struct Compiler<'b> {
    builder: &'b ProgramBuilder,
    prog: Vec<Inst>,
}

impl<'b> Compiler<'b> {
    fn new(builder: &'b ProgramBuilder) -> Self {
        Self {
            builder,
            prog: Vec::new(),
        }
    }

    fn emit(&mut self, inst: Inst) -> Result<usize, String> {
        if self.prog.len() >= MAX_PROGRAM_INSTS {
            return Err("pattern is too large to compile".into());
        }
        self.prog.push(inst);
        Ok(self.prog.len() - 1)
    }

    fn intern(&self, class: &CharClass) -> usize {
        let mut classes = self.builder.classes.borrow_mut();
        classes.push(class.clone());
        classes.len() - 1
    }

    fn simple_item(&self, node: &Node) -> Option<SimpleItem> {
        match node {
            Node::Char { ch, icase } => Some(SimpleItem::Char {
                ch: *ch,
                icase: *icase,
            }),
            Node::Any { dotall } => Some(SimpleItem::Any { dotall: *dotall }),
            Node::Class(class) => Some(SimpleItem::Class(self.intern(class))),
            _ => None,
        }
    }

    fn compile(&mut self, node: &Node) -> Result<(), String> {
        match node {
            Node::Empty => Ok(()),
            Node::Char { ch, icase } => {
                self.emit(Inst::Char {
                    ch: *ch,
                    icase: *icase,
                })?;
                Ok(())
            }
            Node::Any { dotall } => {
                self.emit(Inst::Any { dotall: *dotall })?;
                Ok(())
            }
            Node::Class(class) => {
                let index = self.intern(class);
                self.emit(Inst::Class(index))?;
                Ok(())
            }
            Node::Seq(items) => {
                for item in items {
                    self.compile(item)?;
                }
                Ok(())
            }
            Node::Alt(branches) => {
                let mut jumps = Vec::new();
                for (i, branch) in branches.iter().enumerate() {
                    if i + 1 < branches.len() {
                        let split = self.emit(Inst::Split(0, 0))?;
                        let body = self.prog.len();
                        self.compile(branch)?;
                        jumps.push(self.emit(Inst::Jmp(0))?);
                        let after = self.prog.len();
                        self.prog[split] = Inst::Split(body, after);
                    } else {
                        self.compile(branch)?;
                    }
                }
                let end = self.prog.len();
                for jump in jumps {
                    self.prog[jump] = Inst::Jmp(end);
                }
                Ok(())
            }
            Node::Group { index, node } => {
                if let Some(index) = index {
                    self.emit(Inst::Save(2 * index))?;
                    self.compile(node)?;
                    self.emit(Inst::Save(2 * index + 1))?;
                } else {
                    self.compile(node)?;
                }
                Ok(())
            }
            Node::Assert(kind) => {
                self.emit(Inst::Assert(*kind))?;
                Ok(())
            }
            Node::Backref { group, icase } => {
                self.emit(Inst::Backref {
                    group: *group,
                    icase: *icase,
                })?;
                Ok(())
            }
            Node::Look {
                node,
                negated,
                behind,
            } => {
                let behind_max = if *behind {
                    match max_len(node) {
                        Some(len) => len,
                        None => {
                            // Apple: the length of a look-behind match "must
                            // not be unbounded (no * or + operators)".
                            note_pattern_feature("unbounded look-behind");
                            return Err(
                                "look-behind pattern must have a bounded length".to_string()
                            );
                        }
                    }
                } else {
                    0
                };
                let mut sub = Compiler::new(self.builder);
                sub.emit(Inst::Save(0))?;
                sub.compile(node)?;
                sub.emit(Inst::Save(1))?;
                sub.emit(Inst::Match)?;
                let program = {
                    let mut programs = self.builder.programs.borrow_mut();
                    programs.push(sub.prog);
                    programs.len()
                };
                self.emit(Inst::Look {
                    program,
                    negated: *negated,
                    behind: *behind,
                    behind_max,
                })?;
                Ok(())
            }
            Node::Repeat {
                node,
                min,
                max,
                greedy,
                atomic,
            } => {
                if let Some(item) = self.simple_item(node) {
                    self.emit(Inst::Greedy {
                        item,
                        min: *min,
                        max: max.unwrap_or(u32::MAX),
                        greedy: *greedy,
                        atomic: *atomic,
                    })?;
                    return Ok(());
                }
                if *atomic {
                    // A possessive quantifier over a group needs a cut
                    // instruction the engine does not have; run it greedy and
                    // say so rather than silently changing the match.
                    note_pattern_feature("possessive quantifier over a group");
                }
                for _ in 0..*min {
                    self.compile(node)?;
                }
                match max {
                    None => {
                        let split = self.emit(Inst::Split(0, 0))?;
                        let body = self.prog.len();
                        self.compile(node)?;
                        self.emit(Inst::Jmp(split))?;
                        let after = self.prog.len();
                        self.prog[split] = if *greedy {
                            Inst::Split(body, after)
                        } else {
                            Inst::Split(after, body)
                        };
                    }
                    Some(max) => {
                        for _ in 0..max.saturating_sub(*min) {
                            let split = self.emit(Inst::Split(0, 0))?;
                            let body = self.prog.len();
                            self.compile(node)?;
                            let after = self.prog.len();
                            self.prog[split] = if *greedy {
                                Inst::Split(body, after)
                            } else {
                                Inst::Split(after, body)
                            };
                        }
                    }
                }
                Ok(())
            }
        }
    }
}

/// A compiled pattern with everything the matcher needs.
#[derive(Debug)]
struct Compiled {
    pattern: String,
    options: u64,
    flags: Flags,
    main: Vec<Inst>,
    programs: Vec<Vec<Inst>>,
    classes: Vec<CharClass>,
    groups: usize,
}

fn compile_pattern(pattern: &str, options: u64) -> Result<Compiled, String> {
    if pattern.chars().count() > MAX_PATTERN_CHARS {
        return Err(format!(
            "pattern longer than {MAX_PATTERN_CHARS} characters"
        ));
    }
    let flags = Flags::from_options(options);
    if flags.unicode_words {
        note_missing(
            "NSRegularExpression option NSRegularExpressionUseUnicodeWordBoundaries",
            "uax29-segmentation-approximated",
        );
    }
    let mut parser = if options & OPT_IGNORE_METACHARACTERS != 0 {
        let node = Node::Seq(
            pattern
                .chars()
                .map(|c| Node::Char {
                    ch: c,
                    icase: false,
                })
                .collect(),
        );
        let builder = ProgramBuilder {
            classes: std::cell::RefCell::new(Vec::new()),
            programs: std::cell::RefCell::new(Vec::new()),
        };
        let mut compiler = Compiler::new(&builder);
        compiler.emit(Inst::Save(0))?;
        compiler.compile(&node)?;
        compiler.emit(Inst::Save(1))?;
        compiler.emit(Inst::Match)?;
        return Ok(Compiled {
            pattern: pattern.to_string(),
            options,
            flags,
            main: compiler.prog,
            programs: builder.programs.into_inner(),
            classes: builder.classes.into_inner(),
            groups: 0,
        });
    } else if options & OPT_ALLOW_COMMENTS_AND_WHITESPACE != 0 {
        let src = strip_extended(&pattern.chars().collect::<Vec<_>>());
        Parser::new(src, flags)
    } else {
        Parser::new(pattern.chars().collect(), flags)
    };

    let node = parser.parse()?;
    let groups = parser.groups;
    let effective = parser.flags;
    let builder = ProgramBuilder {
        classes: std::cell::RefCell::new(Vec::new()),
        programs: std::cell::RefCell::new(Vec::new()),
    };
    let mut compiler = Compiler::new(&builder);
    compiler.emit(Inst::Save(0))?;
    compiler.compile(&node)?;
    compiler.emit(Inst::Save(1))?;
    compiler.emit(Inst::Match)?;
    Ok(Compiled {
        pattern: pattern.to_string(),
        options,
        flags: effective,
        main: compiler.prog,
        programs: builder.programs.into_inner(),
        classes: builder.classes.into_inner(),
        groups,
    })
}

// ---------------------------------------------------------------------------
// Matcher
// ---------------------------------------------------------------------------

enum Search {
    Found(Vec<Option<usize>>),
    NoMatch,
    Aborted,
}

struct Matcher<'a> {
    text: &'a [char],
    compiled: &'a Compiled,
    steps: Cell<u32>,
    depth: Cell<u32>,
}

impl<'a> Matcher<'a> {
    fn new(text: &'a [char], compiled: &'a Compiled) -> Self {
        Self {
            text,
            compiled,
            steps: Cell::new(0),
            depth: Cell::new(0),
        }
    }

    fn caps_len(&self) -> usize {
        2 * (self.compiled.groups + 1)
    }

    fn program(&self, id: usize) -> &[Inst] {
        if id == 0 {
            &self.compiled.main
        } else {
            &self.compiled.programs[id - 1]
        }
    }

    fn is_lt(&self, c: char) -> bool {
        is_line_terminator(c, self.compiled.flags.unix_lines)
    }

    fn simple_matches(&self, item: SimpleItem, c: char) -> bool {
        match item {
            SimpleItem::Char { ch, icase } => char_eq(c, ch, icase),
            SimpleItem::Any { dotall } => dotall || !self.is_lt(c),
            SimpleItem::Class(index) => class_matches(
                &self.compiled.classes[index],
                c,
                self.compiled.flags.unicode_words,
            ),
        }
    }

    fn exec(
        &self,
        prog_id: usize,
        pc: usize,
        pos: usize,
        caps: &mut Vec<Option<usize>>,
    ) -> Option<bool> {
        // Recursion depth is bounded explicitly: a backtracking engine can
        // otherwise overflow the host stack on a pathological pattern before
        // the step budget runs out.
        let depth = self.depth.get() + 1;
        if depth > DEPTH_LIMIT {
            return None;
        }
        self.depth.set(depth);
        let outcome = self.exec_inner(prog_id, pc, pos, caps);
        self.depth.set(depth - 1);
        outcome
    }

    fn exec_inner(
        &self,
        prog_id: usize,
        pc: usize,
        pos: usize,
        caps: &mut Vec<Option<usize>>,
    ) -> Option<bool> {
        let step = self.steps.get() + 1;
        if step > STEP_LIMIT {
            return None;
        }
        self.steps.set(step);
        let prog = self.program(prog_id);
        let inst = prog.get(pc)?;
        match inst {
            Inst::Char { ch, icase } => {
                if pos < self.text.len() && char_eq(self.text[pos], *ch, *icase) {
                    self.exec(prog_id, pc + 1, pos + 1, caps)
                } else {
                    Some(false)
                }
            }
            Inst::Any { dotall } => {
                if pos < self.text.len() && (*dotall || !self.is_lt(self.text[pos])) {
                    self.exec(prog_id, pc + 1, pos + 1, caps)
                } else {
                    Some(false)
                }
            }
            Inst::Class(index) => {
                if pos < self.text.len()
                    && class_matches(
                        &self.compiled.classes[*index],
                        self.text[pos],
                        self.compiled.flags.unicode_words,
                    )
                {
                    self.exec(prog_id, pc + 1, pos + 1, caps)
                } else {
                    Some(false)
                }
            }
            Inst::Greedy {
                item,
                min,
                max,
                greedy,
                atomic,
            } => {
                let mut run = 0usize;
                while run < *max as usize
                    && pos + run < self.text.len()
                    && self.simple_matches(*item, self.text[pos + run])
                {
                    run += 1;
                }
                let lo = *min as usize;
                if run < lo {
                    return Some(false);
                }
                if *atomic {
                    // Possessive: commit to the longest run, no retry.
                    return self.exec(prog_id, pc + 1, pos + run, caps);
                }
                let snapshot = caps.clone();
                let mut n = if *greedy { run } else { lo };
                loop {
                    match self.exec(prog_id, pc + 1, pos + n, caps) {
                        Some(true) => return Some(true),
                        None => return None,
                        Some(false) => {}
                    }
                    *caps = snapshot.clone();
                    if *greedy {
                        if n == lo {
                            break;
                        }
                        n -= 1;
                    } else {
                        if n == run {
                            break;
                        }
                        n += 1;
                    }
                }
                Some(false)
            }
            Inst::Split(a, b) => {
                let snapshot = caps.clone();
                match self.exec(prog_id, *a, pos, caps) {
                    Some(true) => Some(true),
                    None => None,
                    Some(false) => {
                        *caps = snapshot;
                        self.exec(prog_id, *b, pos, caps)
                    }
                }
            }
            Inst::Jmp(target) => self.exec(prog_id, *target, pos, caps),
            Inst::Save(slot) => {
                if *slot < caps.len() {
                    caps[*slot] = Some(pos);
                }
                self.exec(prog_id, pc + 1, pos, caps)
            }
            Inst::Assert(kind) => {
                let len = self.text.len();
                let ok = match kind {
                    AssertKind::StartText => pos == 0,
                    AssertKind::EndText | AssertKind::EndTextZ => {
                        pos == len || (pos + 1 == len && self.is_lt(self.text[pos]))
                    }
                    AssertKind::StartLine => pos == 0 || self.is_lt(self.text[pos - 1]),
                    AssertKind::EndLine => pos == len || self.is_lt(self.text[pos]),
                    AssertKind::WordBoundary | AssertKind::NotWordBoundary => {
                        let unicode = self.compiled.flags.unicode_words;
                        let before = pos > 0 && is_word(self.text[pos - 1], unicode);
                        let after = pos < len && is_word(self.text[pos], unicode);
                        let boundary = before != after;
                        if *kind == AssertKind::WordBoundary {
                            boundary
                        } else {
                            !boundary
                        }
                    }
                };
                if ok {
                    self.exec(prog_id, pc + 1, pos, caps)
                } else {
                    Some(false)
                }
            }
            Inst::Backref { group, icase } => {
                let start = caps.get(2 * group).copied().flatten();
                let end = caps.get(2 * group + 1).copied().flatten();
                let (Some(start), Some(end)) = (start, end) else {
                    return Some(false);
                };
                let len = end.saturating_sub(start);
                if pos + len > self.text.len() {
                    return Some(false);
                }
                for k in 0..len {
                    if !char_eq(self.text[start + k], self.text[pos + k], *icase) {
                        return Some(false);
                    }
                }
                self.exec(prog_id, pc + 1, pos + len, caps)
            }
            Inst::Look {
                program,
                negated,
                behind,
                behind_max,
            } => {
                let mut sub_caps = vec![None; self.caps_len()];
                let mut hit = false;
                if *behind {
                    let lowest = pos.saturating_sub(*behind_max);
                    let mut start = pos + 1;
                    while start > lowest {
                        start -= 1;
                        for slot in sub_caps.iter_mut() {
                            *slot = None;
                        }
                        match self.exec(*program, 0, start, &mut sub_caps) {
                            None => return None,
                            Some(true) if sub_caps.get(1).copied().flatten() == Some(pos) => {
                                hit = true;
                                break;
                            }
                            _ => {}
                        }
                    }
                } else {
                    match self.exec(*program, 0, pos, &mut sub_caps) {
                        None => return None,
                        Some(true) => hit = true,
                        Some(false) => {}
                    }
                }
                if hit != *negated {
                    self.exec(prog_id, pc + 1, pos, caps)
                } else {
                    Some(false)
                }
            }
            Inst::Match => Some(true),
        }
    }

    fn find_at(&self, start: usize) -> Search {
        self.steps.set(0);
        let mut caps = vec![None; self.caps_len()];
        match self.exec(0, 0, start, &mut caps) {
            Some(true) => Search::Found(caps),
            Some(false) => Search::NoMatch,
            None => Search::Aborted,
        }
    }

    /// Leftmost match at or after `from`; `anchored` only tries `from`.
    fn search(&self, from: usize, anchored: bool) -> Search {
        let len = self.text.len();
        let mut start = from;
        loop {
            match self.find_at(start) {
                Search::Found(caps) => return Search::Found(caps),
                Search::Aborted => return Search::Aborted,
                Search::NoMatch => {}
            }
            if anchored || start >= len {
                return Search::NoMatch;
            }
            start += 1;
        }
    }
}

/// All non-overlapping matches inside the text, as capture slots in character
/// indices. An empty match advances one character so the search terminates.
fn all_matches(
    compiled: &Compiled,
    text: &[char],
    opts: u64,
) -> Result<Vec<Vec<Option<usize>>>, ()> {
    let matcher = Matcher::new(text, compiled);
    let anchored = opts & MATCH_ANCHORED != 0;
    let mut out = Vec::new();
    let mut pos = 0usize;
    loop {
        match matcher.search(pos, anchored) {
            Search::Found(caps) => {
                let (Some(start), Some(end)) = (caps[0], caps[1]) else {
                    break;
                };
                out.push(caps);
                if anchored {
                    break;
                }
                let next = if end > start { end } else { start + 1 };
                if next > text.len() {
                    break;
                }
                pos = next;
            }
            Search::NoMatch => break,
            Search::Aborted => return Err(()),
        }
    }
    Ok(out)
}

fn first_match(
    compiled: &Compiled,
    text: &[char],
    opts: u64,
) -> Result<Option<Vec<Option<usize>>>, ()> {
    match Matcher::new(text, compiled).search(0, opts & MATCH_ANCHORED != 0) {
        Search::Found(caps) => Ok(Some(caps)),
        Search::NoMatch => Ok(None),
        Search::Aborted => Err(()),
    }
}

// ---------------------------------------------------------------------------
// UTF-16 range conversion
// ---------------------------------------------------------------------------

/// `prefix[i]` is the UTF-16 offset of character `i`; length is chars + 1.
fn utf16_prefix(text: &str) -> Vec<usize> {
    let mut prefix = Vec::with_capacity(text.len() + 1);
    let mut offset = 0usize;
    prefix.push(0);
    for c in text.chars() {
        offset += c.len_utf16();
        prefix.push(offset);
    }
    prefix
}

/// Character index at or before `offset` in UTF-16 units.
fn char_index_floor(prefix: &[usize], offset: usize) -> usize {
    match prefix.binary_search(&offset) {
        Ok(i) => i,
        Err(i) => i.saturating_sub(1),
    }
}

/// Character index at or after `offset` in UTF-16 units.
fn char_index_ceil(prefix: &[usize], offset: usize) -> usize {
    match prefix.binary_search(&offset) {
        Ok(i) => i,
        Err(i) => i.min(prefix.len() - 1),
    }
}

/// Convert an `NSRange` to character indices, clamping to the string.
fn region_chars(prefix: &[usize], location: u64, length: u64) -> (usize, usize) {
    let last = prefix.len() - 1;
    if location > prefix[last] as u64 || location.saturating_add(length) > prefix[last] as u64 {
        note_missing("NSRegularExpression out-of-range NSRange", "range-clamped");
    }
    let start_off = location.min(prefix[last] as u64) as usize;
    let end_off = location.saturating_add(length).min(prefix[last] as u64) as usize;
    let start = char_index_floor(prefix, start_off).min(last);
    let end = char_index_ceil(prefix, end_off).min(last);
    (start, end.max(start))
}

// ---------------------------------------------------------------------------
// Object registries
// ---------------------------------------------------------------------------

static REGEXES: OnceLock<Mutex<HashMap<u64, Arc<Compiled>>>> = OnceLock::new();
static RESULTS: OnceLock<Mutex<HashMap<u64, Vec<Option<(usize, usize)>>>>> = OnceLock::new();

fn store_regex(object: u64, compiled: Arc<Compiled>) {
    let map = REGEXES.get_or_init(|| Mutex::new(HashMap::new()));
    map.lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(object, compiled);
}

fn compiled_for(object: u64) -> Option<Arc<Compiled>> {
    let map = REGEXES.get_or_init(|| Mutex::new(HashMap::new()));
    map.lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&object)
        .cloned()
}

fn store_result(g: &mut FrameworkState, ranges: Vec<Option<(usize, usize)>>) -> u64 {
    let object = g.objc.alloc_object("NSTextCheckingResult");
    let map = RESULTS.get_or_init(|| Mutex::new(HashMap::new()));
    map.lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(object, ranges);
    object
}

fn result_ranges(object: u64) -> Option<Vec<Option<(usize, usize)>>> {
    let map = RESULTS.get_or_init(|| Mutex::new(HashMap::new()));
    map.lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&object)
        .cloned()
}

// ---------------------------------------------------------------------------
// Escaping helpers
// ---------------------------------------------------------------------------

fn escape_pattern(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(
            c,
            '\\' | '^' | '$' | '.' | '|' | '?' | '*' | '+' | '(' | ')' | '[' | ']' | '{' | '}'
        ) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn escape_template(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c == '\\' || c == '$' {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Expand an `NSRegularExpression` template: `$0`-`$9` name capture groups,
/// `\` makes the next character literal.
fn expand_template(template: &str, groups: &[Option<String>]) -> String {
    let chars: Vec<char> = template.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' && i + 1 < chars.len() {
            out.push(chars[i + 1]);
            i += 2;
            continue;
        }
        if c == '$' && i + 1 < chars.len() && chars[i + 1].is_ascii_digit() {
            let mut j = i + 1;
            let mut number = 0usize;
            while j < chars.len() && chars[j].is_ascii_digit() {
                number = number * 10 + (chars[j] as u8 - b'0') as usize;
                j += 1;
                if number > 99 {
                    break;
                }
            }
            match groups.get(number).and_then(|g| g.as_ref()) {
                Some(text) => out.push_str(text),
                None => {
                    if number < groups.len() {
                        // Unmatched group expands to nothing, as ICU does.
                    } else {
                        out.push_str(&chars[i..j].iter().collect::<String>());
                    }
                }
            }
            i = j;
            continue;
        }
        out.push(c);
        i += 1;
    }
    out
}

// ---------------------------------------------------------------------------
// Framework glue
// ---------------------------------------------------------------------------

fn ns_text(g: &FrameworkState, object: u64, selector: &str) -> Option<String> {
    if object == 0 {
        return None;
    }
    match g.get_string(object) {
        Some(text) => Some(text.to_string()),
        None => {
            let name = format!("NSRegularExpression {selector} non-NSString argument");
            note_missing(&name, "string-argument-unreadable");
            None
        }
    }
}

fn note_matching_options(options: u64) {
    if options & MATCH_REPORT_PROGRESS != 0 {
        note_missing(
            "NSRegularExpression matching option NSMatchingReportProgress",
            "progress-callback-unsupported",
        );
    }
    if options & MATCH_REPORT_COMPLETION != 0 {
        note_missing(
            "NSRegularExpression matching option NSMatchingReportCompletion",
            "progress-callback-unsupported",
        );
    }
    if options & MATCH_WITH_TRANSPARENT_BOUNDS != 0 {
        note_missing(
            "NSRegularExpression matching option NSMatchingWithTransparentBounds",
            "region-bounds-unsupported",
        );
    }
    if options & MATCH_WITHOUT_ANCHORING_BOUNDS != 0 {
        note_missing(
            "NSRegularExpression matching option NSMatchingWithoutAnchoringBounds",
            "region-bounds-unsupported",
        );
    }
}

/// Compile `pattern`, returning the object id or nil (0). The `NSError`
/// out-parameter is deliberately left untouched; see the module docs.
fn make_regular_expression(
    g: &mut FrameworkState,
    existing: Option<u64>,
    pattern: &str,
    options: u64,
    selector: &str,
) -> u64 {
    match compile_pattern(pattern, options) {
        Ok(compiled) => {
            let object = match existing {
                Some(object) => object,
                None => g.objc.alloc_object("NSRegularExpression"),
            };
            store_regex(object, Arc::new(compiled));
            object
        }
        Err(message) => {
            eprintln!(
                "[wineglass:regex] {selector} invalid pattern {:?}: {message}",
                pattern
            );
            let name = format!("NSRegularExpression {selector} invalid pattern error unpopulated");
            note_missing(&name, "nserror-out-parameter-unsupported");
            0
        }
    }
}

/// Expand the captures of one match into the strings a template can name.
fn group_texts(text: &[char], caps: &[Option<usize>], group_count: usize) -> Vec<Option<String>> {
    let mut out = Vec::with_capacity(group_count + 1);
    for group in 0..=group_count {
        let start = caps.get(2 * group).copied().flatten();
        let end = caps.get(2 * group + 1).copied().flatten();
        out.push(match (start, end) {
            (Some(start), Some(end)) if end >= start && end <= text.len() => {
                Some(text[start..end].iter().collect())
            }
            _ => None,
        });
    }
    out
}

fn match_ranges_utf16(
    prefix: &[usize],
    offset: usize,
    caps: &[Option<usize>],
    total: usize,
) -> Vec<Option<(usize, usize)>> {
    let mut out = Vec::with_capacity(total);
    for group in 0..total {
        let start = caps.get(2 * group).copied().flatten();
        let end = caps.get(2 * group + 1).copied().flatten();
        out.push(match (start, end) {
            (Some(start), Some(end)) if end >= start => {
                let (a, b) = (
                    prefix[start.min(prefix.len() - 1)] + offset,
                    prefix[end.min(prefix.len() - 1)] + offset,
                );
                Some((a, b - a))
            }
            _ => None,
        });
    }
    out
}

/// `+escapedPatternForString:`, `+escapedTemplateForString:` and
/// `+regularExpressionWithPattern:options:error:`.
pub(crate) fn class_message(
    g: &mut FrameworkState,
    cls: &str,
    sel: &str,
    args: &[u64; 8],
) -> Option<StubOutcome> {
    if cls != "NSRegularExpression" {
        return None;
    }
    Some(match sel {
        "regularExpressionWithPattern:options:error:" | "regularExpressionWithPattern:options:" => {
            let Some(pattern) = ns_text(g, args[2], sel) else {
                return Some(StubOutcome::Return(0));
            };
            let object = make_regular_expression(g, None, &pattern, args[3], sel);
            StubOutcome::Return(object)
        }
        "escapedPatternForString:" => match ns_text(g, args[2], sel) {
            Some(text) => StubOutcome::Return(g.ns_string(escape_pattern(&text))),
            None => StubOutcome::Return(0),
        },
        "escapedTemplateForString:" => match ns_text(g, args[2], sel) {
            Some(text) => StubOutcome::Return(g.ns_string(escape_template(&text))),
            None => StubOutcome::Return(0),
        },
        _ => return None,
    })
}

fn checking_result_message(receiver: u64, sel: &str, args: &[u64; 8]) -> Option<StubOutcome> {
    let ranges = result_ranges(receiver);
    Some(match sel {
        "resultType" => StubOutcome::Return(TEXT_CHECKING_TYPE_REGULAR_EXPRESSION),
        "range" => {
            let (location, length) = ranges
                .as_ref()
                .and_then(|r| r.first().copied().flatten())
                .map(|(l, n)| (l as u64, n as u64))
                .unwrap_or((NS_NOT_FOUND, 0));
            StubOutcome::Return2(location, length)
        }
        "numberOfRanges" => {
            StubOutcome::Return(ranges.as_ref().map(|r| r.len() as u64).unwrap_or(0))
        }
        "rangeAtIndex:" => {
            let index = args[2] as usize;
            let (location, length) = ranges
                .as_ref()
                .and_then(|r| r.get(index).copied().flatten())
                .map(|(l, n)| (l as u64, n as u64))
                .unwrap_or((NS_NOT_FOUND, 0));
            StubOutcome::Return2(location, length)
        }
        _ => return None,
    })
}

/// `NSRegularExpression` and `NSTextCheckingResult` instance messages.
pub(crate) fn instance_message(
    g: &mut FrameworkState,
    receiver: u64,
    sel: &str,
    args: &[u64; 8],
) -> Option<StubOutcome> {
    let cls = g.objc.object_class(receiver)?.to_string();
    if cls == "NSTextCheckingResult" {
        return checking_result_message(receiver, sel, args);
    }
    if cls != "NSRegularExpression" && !g.objc.is_subclass_of(&cls, "NSRegularExpression") {
        return None;
    }
    Some(match sel {
        "initWithPattern:options:error:" | "initWithPattern:options:" => {
            let Some(pattern) = ns_text(g, args[2], sel) else {
                return Some(StubOutcome::Return(0));
            };
            StubOutcome::Return(make_regular_expression(
                g,
                Some(receiver),
                &pattern,
                args[3],
                sel,
            ))
        }
        "pattern" => match compiled_for(receiver) {
            Some(compiled) => StubOutcome::Return(g.ns_string(compiled.pattern.clone())),
            None => StubOutcome::Return(0),
        },
        "options" => StubOutcome::Return(compiled_for(receiver).map(|c| c.options).unwrap_or(0)),
        "numberOfMatchesInString:options:range:" => {
            let Some(text) = ns_text(g, args[2], sel) else {
                return Some(StubOutcome::Return(0));
            };
            let Some(compiled) = compiled_for(receiver) else {
                note_missing(
                    "NSRegularExpression uninitialised receiver",
                    "receiver-not-compiled",
                );
                return Some(StubOutcome::Return(0));
            };
            note_matching_options(args[3]);
            let prefix = utf16_prefix(&text);
            let (start, end) = region_chars(&prefix, args[4], args[5]);
            let chars: Vec<char> = text.chars().collect();
            match all_matches(&compiled, &chars[start..end], args[3]) {
                Ok(matches) => StubOutcome::Return(matches.len() as u64),
                Err(()) => {
                    note_missing(
                        "NSRegularExpression backtracking budget exceeded",
                        "match-aborted",
                    );
                    StubOutcome::Return(0)
                }
            }
        }
        "matchesInString:options:range:" => {
            let Some(text) = ns_text(g, args[2], sel) else {
                return Some(StubOutcome::Return(0));
            };
            let Some(compiled) = compiled_for(receiver) else {
                note_missing(
                    "NSRegularExpression uninitialised receiver",
                    "receiver-not-compiled",
                );
                return Some(StubOutcome::Return(0));
            };
            note_matching_options(args[3]);
            let prefix = utf16_prefix(&text);
            let (start, end) = region_chars(&prefix, args[4], args[5]);
            let chars: Vec<char> = text.chars().collect();
            let matches = match all_matches(&compiled, &chars[start..end], args[3]) {
                Ok(matches) => matches,
                Err(()) => {
                    note_missing(
                        "NSRegularExpression backtracking budget exceeded",
                        "match-aborted",
                    );
                    return Some(StubOutcome::Return(0));
                }
            };
            let mut ids = Vec::with_capacity(matches.len());
            for caps in &matches {
                let ranges = match_ranges_utf16(&prefix, prefix[start], caps, compiled.groups + 1);
                ids.push(store_result(g, ranges));
            }
            let array = g.objc.alloc_object("NSArray");
            g.arrays.insert(array, ids);
            StubOutcome::Return(array)
        }
        "firstMatchInString:options:range:" => {
            let Some(text) = ns_text(g, args[2], sel) else {
                return Some(StubOutcome::Return(0));
            };
            let Some(compiled) = compiled_for(receiver) else {
                note_missing(
                    "NSRegularExpression uninitialised receiver",
                    "receiver-not-compiled",
                );
                return Some(StubOutcome::Return(0));
            };
            note_matching_options(args[3]);
            let prefix = utf16_prefix(&text);
            let (start, end) = region_chars(&prefix, args[4], args[5]);
            let chars: Vec<char> = text.chars().collect();
            match first_match(&compiled, &chars[start..end], args[3]) {
                Ok(Some(caps)) => {
                    let ranges =
                        match_ranges_utf16(&prefix, prefix[start], &caps, compiled.groups + 1);
                    StubOutcome::Return(store_result(g, ranges))
                }
                Ok(None) => StubOutcome::Return(0),
                Err(()) => {
                    note_missing(
                        "NSRegularExpression backtracking budget exceeded",
                        "match-aborted",
                    );
                    StubOutcome::Return(0)
                }
            }
        }
        "rangeOfFirstMatchInString:options:range:" => {
            let Some(text) = ns_text(g, args[2], sel) else {
                return Some(StubOutcome::Return2(NS_NOT_FOUND, 0));
            };
            let Some(compiled) = compiled_for(receiver) else {
                note_missing(
                    "NSRegularExpression uninitialised receiver",
                    "receiver-not-compiled",
                );
                return Some(StubOutcome::Return2(NS_NOT_FOUND, 0));
            };
            note_matching_options(args[3]);
            let prefix = utf16_prefix(&text);
            let (start, end) = region_chars(&prefix, args[4], args[5]);
            let chars: Vec<char> = text.chars().collect();
            match first_match(&compiled, &chars[start..end], args[3]) {
                Ok(Some(caps)) => {
                    let offset = prefix[start];
                    let location = caps[0].map(|i| prefix[i] + offset).unwrap_or(0);
                    let finish = caps[1].map(|i| prefix[i] + offset).unwrap_or(0);
                    StubOutcome::Return2(location as u64, finish.saturating_sub(location) as u64)
                }
                Ok(None) => StubOutcome::Return2(NS_NOT_FOUND, 0),
                Err(()) => {
                    note_missing(
                        "NSRegularExpression backtracking budget exceeded",
                        "match-aborted",
                    );
                    StubOutcome::Return2(NS_NOT_FOUND, 0)
                }
            }
        }
        "stringByReplacingMatchesInString:options:range:withTemplate:" => {
            let Some(text) = ns_text(g, args[2], sel) else {
                return Some(StubOutcome::Return(0));
            };
            let Some(template) =
                ns_text(g, args[6], "stringByReplacingMatchesInString:withTemplate:")
            else {
                return Some(StubOutcome::Return(0));
            };
            let Some(compiled) = compiled_for(receiver) else {
                note_missing(
                    "NSRegularExpression uninitialised receiver",
                    "receiver-not-compiled",
                );
                return Some(StubOutcome::Return(0));
            };
            note_matching_options(args[3]);
            let prefix = utf16_prefix(&text);
            let (start, end) = region_chars(&prefix, args[4], args[5]);
            let chars: Vec<char> = text.chars().collect();
            let matches = match all_matches(&compiled, &chars[start..end], args[3]) {
                Ok(matches) => matches,
                Err(()) => {
                    note_missing(
                        "NSRegularExpression backtracking budget exceeded",
                        "match-aborted",
                    );
                    return Some(StubOutcome::Return(g.ns_string(text)));
                }
            };
            let mut out = String::new();
            let mut cursor = start;
            for caps in &matches {
                let (Some(match_start), Some(match_end)) = (caps[0], caps[1]) else {
                    continue;
                };
                out.extend(chars[cursor..start + match_start].iter());
                let groups = group_texts(&chars[start..end], caps, compiled.groups);
                out.push_str(&expand_template(&template, &groups));
                cursor = start + match_end;
            }
            out.extend(chars[cursor..].iter());
            StubOutcome::Return(g.ns_string(out))
        }
        "replaceMatchesInString:options:range:withTemplate:" => {
            let target = args[2];
            let cls = g.objc.object_class(target).unwrap_or("").to_string();
            if !g.objc.is_subclass_of(&cls, "NSMutableString") && cls != "NSMutableString" {
                note_missing(
                    "NSRegularExpression replaceMatchesInString: on immutable NSString",
                    "immutable-receiver",
                );
                return Some(StubOutcome::Return(0));
            }
            let Some(text) = ns_text(g, target, sel) else {
                return Some(StubOutcome::Return(0));
            };
            let Some(template) = ns_text(g, args[6], "replaceMatchesInString:withTemplate:") else {
                return Some(StubOutcome::Return(0));
            };
            let Some(compiled) = compiled_for(receiver) else {
                note_missing(
                    "NSRegularExpression uninitialised receiver",
                    "receiver-not-compiled",
                );
                return Some(StubOutcome::Return(0));
            };
            note_matching_options(args[3]);
            let prefix = utf16_prefix(&text);
            let (start, end) = region_chars(&prefix, args[4], args[5]);
            let chars: Vec<char> = text.chars().collect();
            let matches = match all_matches(&compiled, &chars[start..end], args[3]) {
                Ok(matches) => matches,
                Err(()) => {
                    note_missing(
                        "NSRegularExpression backtracking budget exceeded",
                        "match-aborted",
                    );
                    return Some(StubOutcome::Return(0));
                }
            };
            let mut out = String::new();
            let mut cursor = start;
            for caps in &matches {
                let (Some(match_start), Some(match_end)) = (caps[0], caps[1]) else {
                    continue;
                };
                out.extend(chars[cursor..start + match_start].iter());
                let groups = group_texts(&chars[start..end], caps, compiled.groups);
                out.push_str(&expand_template(&template, &groups));
                cursor = start + match_end;
            }
            out.extend(chars[cursor..].iter());
            let count = matches.len() as u64;
            g.strings.insert(target, out);
            StubOutcome::Return(count)
        }
        "replacementStringForResult:inString:offset:template:" => {
            let result = args[2];
            let Some(text) = ns_text(g, args[3], sel) else {
                return Some(StubOutcome::Return(0));
            };
            let Some(template) = ns_text(g, args[5], sel) else {
                return Some(StubOutcome::Return(0));
            };
            let Some(ranges) = result_ranges(result) else {
                note_missing(
                    "NSRegularExpression replacementStringForResult: unknown result",
                    "unknown-result-object",
                );
                return Some(StubOutcome::Return(0));
            };
            let offset = args[4] as i64;
            let chars: Vec<char> = text.chars().collect();
            let prefix = utf16_prefix(&text);
            let mut groups = Vec::with_capacity(ranges.len());
            for range in &ranges {
                groups.push(match range {
                    Some((location, length)) => {
                        let base = *location as i64 + offset;
                        if base < 0 {
                            None
                        } else {
                            let (a, b) = region_chars(&prefix, base as u64, *length as u64);
                            Some(chars[a..b].iter().collect())
                        }
                    }
                    None => None,
                });
            }
            StubOutcome::Return(g.ns_string(expand_template(&template, &groups)))
        }
        "enumerateMatchesInString:options:range:usingBlock:" => {
            note_missing(
                "NSRegularExpression enumerateMatchesInString:options:range:usingBlock:",
                "guest-block-invoke-unsupported",
            );
            StubOutcome::Return(0)
        }
        _ => return None,
    })
}

// ---------------------------------------------------------------------------
// Tests: one group per implemented method family plus an engine semantics
// table. They run against a bare `FrameworkState`, so every path exercised is
// the real dispatch code the guest calls.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> FrameworkState {
        FrameworkState::new()
    }

    fn utf16_len(text: &str) -> u64 {
        text.encode_utf16().count() as u64
    }

    fn re(g: &mut FrameworkState, pattern: &str, options: u64) -> u64 {
        let pid = g.ns_string(pattern.to_string());
        match class_message(
            g,
            "NSRegularExpression",
            "regularExpressionWithPattern:options:error:",
            &[0, 0, pid, options, 0, 0, 0, 0],
        ) {
            Some(StubOutcome::Return(id)) => id,
            other => panic!("compile {pattern:?} failed: {other:?}"),
        }
    }

    fn string_result(g: &FrameworkState, outcome: Option<StubOutcome>) -> Option<String> {
        match outcome {
            Some(StubOutcome::Return(0)) => None,
            Some(StubOutcome::Return(id)) => Some(g.get_string(id).unwrap().to_string()),
            other => panic!("unexpected outcome {other:?}"),
        }
    }

    fn pair_result(outcome: Option<StubOutcome>) -> (u64, u64) {
        match outcome {
            Some(StubOutcome::Return2(a, b)) => (a, b),
            other => panic!("expected NSRange, got {other:?}"),
        }
    }

    fn count_in(g: &mut FrameworkState, r: u64, text: &str) -> u64 {
        let t = g.ns_string(text.to_string());
        let n = utf16_len(text);
        match instance_message(
            g,
            r,
            "numberOfMatchesInString:options:range:",
            &[r, 0, t, 0, 0, n, 0, 0],
        ) {
            Some(StubOutcome::Return(c)) => c,
            other => panic!("count failed: {other:?}"),
        }
    }

    fn slice_utf16(text: &str, location: u64, length: u64) -> String {
        let units: Vec<u16> = text.encode_utf16().collect();
        String::from_utf16_lossy(&units[location as usize..(location + length) as usize])
    }

    /// Whole-match text from the engine alone, for the semantics table.
    fn engine_first(pattern: &str, options: u64, text: &str) -> Option<String> {
        let compiled = compile_pattern(pattern, options).expect("pattern should compile");
        let chars: Vec<char> = text.chars().collect();
        match first_match(&compiled, &chars, 0) {
            Ok(Some(caps)) => {
                let start = caps[0].expect("match start");
                let end = caps[1].expect("match end");
                Some(chars[start..end].iter().collect())
            }
            Ok(None) => None,
            Err(()) => panic!("search aborted for {pattern:?}"),
        }
    }

    #[test]
    fn escaped_pattern_and_template() {
        let mut g = state();
        let pattern = g.ns_string("a.c(d)[e]".to_string());
        let outcome = class_message(
            &mut g,
            "NSRegularExpression",
            "escapedPatternForString:",
            &[0, 0, pattern, 0, 0, 0, 0, 0],
        );
        let escaped = string_result(&g, outcome).unwrap();
        assert_eq!(escaped, r"a\.c\(d\)\[e\]");
        // The escaped pattern matches the original text literally.
        assert_eq!(
            engine_first(&escaped, 0, "a.c(d)[e]").as_deref(),
            Some("a.c(d)[e]")
        );
        assert_eq!(engine_first(&escaped, 0, "abc(d)[e]"), None);

        let template = g.ns_string("cost: $1 \\ ok".to_string());
        let outcome = class_message(
            &mut g,
            "NSRegularExpression",
            "escapedTemplateForString:",
            &[0, 0, template, 0, 0, 0, 0, 0],
        );
        let escaped = string_result(&g, outcome).unwrap();
        assert_eq!(escaped, "cost: \\$1 \\\\ ok");
    }

    #[test]
    fn compiled_regex_reports_pattern_and_options() {
        let mut g = state();
        let r = re(
            &mut g,
            "ab+c",
            OPT_CASE_INSENSITIVE | OPT_ANCHORS_MATCH_LINES,
        );
        let outcome = instance_message(&mut g, r, "pattern", &[r, 0, 0, 0, 0, 0, 0, 0]);
        let pattern = string_result(&g, outcome).expect("pattern string");
        assert_eq!(pattern, "ab+c");
        assert_eq!(
            instance_message(&mut g, r, "options", &[r, 0, 0, 0, 0, 0, 0, 0]),
            Some(StubOutcome::Return(
                OPT_CASE_INSENSITIVE | OPT_ANCHORS_MATCH_LINES
            ))
        );
        // initWithPattern:options:error: keeps the receiver identity.
        let slot = g.objc.alloc_object("NSRegularExpression");
        let pid = g.ns_string("x+".to_string());
        assert_eq!(
            instance_message(
                &mut g,
                slot,
                "initWithPattern:options:error:",
                &[slot, 0, pid, 0, 0, 0, 0, 0]
            ),
            Some(StubOutcome::Return(slot))
        );
        assert_eq!(count_in(&mut g, slot, "axxb"), 1);
    }

    /// Measured, not asserted: prints how long a realistic scan takes so the
    /// engine's backtracking cost is visible in the log instead of guessed at.
    #[test]
    fn perf_smoke_scan() {
        let mut g = state();
        let text = "the quick brown fox jumps over 13 lazy dogs ".repeat(400);
        let r = re(&mut g, "\\b(\\w+)\\s+(\\d+)?", OPT_CASE_INSENSITIVE);
        let t = g.ns_string(text.clone());
        let total = utf16_len(&text);
        let template = g.ns_string("$1:$2".to_string());
        let started = std::time::Instant::now();
        let hits = count_in(&mut g, r, &text);
        let count_elapsed = started.elapsed();
        let started = std::time::Instant::now();
        let _ = instance_message(
            &mut g,
            r,
            "stringByReplacingMatchesInString:options:range:withTemplate:",
            &[r, 0, t, 0, 0, total, template, 0],
        );
        let replace_elapsed = started.elapsed();
        println!(
            "perf_smoke: {} chars, {hits} matches, count {:?}, replace {:?}",
            total, count_elapsed, replace_elapsed
        );
        assert!(hits > 0);
    }

    #[test]
    fn counts_first_match_and_first_range() {
        let mut g = state();
        let r = re(&mut g, "[a-z]\\d+", 0);
        assert_eq!(count_in(&mut g, r, "a1 b22 c333"), 3);
        assert_eq!(count_in(&mut g, r, "no digits here"), 0);

        let text = "a1 b22 c333";
        let t = g.ns_string(text.to_string());
        let total = utf16_len(text);
        assert_eq!(
            pair_result(instance_message(
                &mut g,
                r,
                "rangeOfFirstMatchInString:options:range:",
                &[r, 0, t, 0, 0, total, 0, 0]
            )),
            (0, 2)
        );
        match instance_message(
            &mut g,
            r,
            "firstMatchInString:options:range:",
            &[r, 0, t, 0, 0, total, 0, 0],
        ) {
            Some(StubOutcome::Return(id)) => assert_ne!(id, 0),
            other => panic!("firstMatch failed: {other:?}"),
        }
        // No match answers {NSNotFound, 0} as documented.
        let miss = re(&mut g, "zzz", 0);
        let t2 = g.ns_string(text.to_string());
        assert_eq!(
            pair_result(instance_message(
                &mut g,
                miss,
                "rangeOfFirstMatchInString:options:range:",
                &[miss, 0, t2, 0, 0, total, 0, 0]
            )),
            (NS_NOT_FOUND, 0)
        );
    }

    #[test]
    fn matches_returns_text_checking_results_with_groups() {
        let mut g = state();
        let r = re(&mut g, "(\\w)(\\d)", 0);
        let text = "a1 b2";
        let t = g.ns_string(text.to_string());
        let total = utf16_len(text);
        let array = match instance_message(
            &mut g,
            r,
            "matchesInString:options:range:",
            &[r, 0, t, 0, 0, total, 0, 0],
        ) {
            Some(StubOutcome::Return(id)) => id,
            other => panic!("matches failed: {other:?}"),
        };
        let ids = g.arrays.get(&array).cloned().expect("array of results");
        assert_eq!(ids.len(), 2);
        let first = ids[0];
        assert_eq!(
            g.objc.object_class(first),
            Some("NSTextCheckingResult"),
            "results must be NSTextCheckingResult objects"
        );
        assert_eq!(
            instance_message(&mut g, first, "resultType", &[first, 0, 0, 0, 0, 0, 0, 0]),
            Some(StubOutcome::Return(TEXT_CHECKING_TYPE_REGULAR_EXPRESSION))
        );
        assert_eq!(
            pair_result(instance_message(
                &mut g,
                first,
                "range",
                &[first, 0, 0, 0, 0, 0, 0, 0]
            )),
            (0, 2)
        );
        assert_eq!(
            instance_message(
                &mut g,
                first,
                "numberOfRanges",
                &[first, 0, 0, 0, 0, 0, 0, 0]
            ),
            Some(StubOutcome::Return(3))
        );
        let (loc, len) = pair_result(instance_message(
            &mut g,
            first,
            "rangeAtIndex:",
            &[first, 0, 1, 0, 0, 0, 0, 0],
        ));
        assert_eq!(slice_utf16(text, loc, len), "a");
        let (loc, len) = pair_result(instance_message(
            &mut g,
            first,
            "rangeAtIndex:",
            &[first, 0, 2, 0, 0, 0, 0, 0],
        ));
        assert_eq!(slice_utf16(text, loc, len), "1");
        // Out-of-bounds group index answers NSNotFound.
        assert_eq!(
            pair_result(instance_message(
                &mut g,
                first,
                "rangeAtIndex:",
                &[first, 0, 9, 0, 0, 0, 0, 0],
            )),
            (NS_NOT_FOUND, 0)
        );
    }

    #[test]
    fn replacement_family() {
        let mut g = state();
        let r = re(&mut g, "(\\d+)", 0);
        let text = "a12b3";
        let t = g.ns_string(text.to_string());
        let template = g.ns_string("<$1>".to_string());
        let total = utf16_len(text);
        let outcome = instance_message(
            &mut g,
            r,
            "stringByReplacingMatchesInString:options:range:withTemplate:",
            &[r, 0, t, 0, 0, total, template, 0],
        );
        let replaced = string_result(&g, outcome).expect("replacement string");
        assert_eq!(replaced, "a<12>b<3>");

        // In-place replacement on an NSMutableString.
        let mutable = g.objc.alloc_object("NSMutableString");
        g.strings.insert(mutable, "x9y".to_string());
        let mt = g.ns_string("<$1>".to_string());
        let count = instance_message(
            &mut g,
            r,
            "replaceMatchesInString:options:range:withTemplate:",
            &[r, 0, mutable, 0, 0, 3, mt, 0],
        );
        assert_eq!(count, Some(StubOutcome::Return(1)));
        assert_eq!(g.get_string(mutable), Some("x<9>y"));
        // An immutable receiver is refused instead of silently mutated.
        let immutable = g.ns_string("x9y".to_string());
        let mt2 = g.ns_string("<$1>".to_string());
        assert_eq!(
            instance_message(
                &mut g,
                r,
                "replaceMatchesInString:options:range:withTemplate:",
                &[r, 0, immutable, 0, 0, 3, mt2, 0],
            ),
            Some(StubOutcome::Return(0))
        );
        assert_eq!(g.get_string(immutable), Some("x9y"));

        // replacementStringForResult:inString:offset:template:
        let text2 = "abc123";
        let t2 = g.ns_string(text2.to_string());
        let first = match instance_message(
            &mut g,
            r,
            "firstMatchInString:options:range:",
            &[r, 0, t2, 0, 0, utf16_len(text2), 0, 0],
        ) {
            Some(StubOutcome::Return(id)) => id,
            other => panic!("firstMatch failed: {other:?}"),
        };
        let tpl = g.ns_string("$1-$0".to_string());
        let outcome = instance_message(
            &mut g,
            r,
            "replacementStringForResult:inString:offset:template:",
            &[r, 0, first, t2, 0, tpl, 0, 0],
        );
        let expanded = string_result(&g, outcome).expect("replacementStringForResult");
        assert_eq!(expanded, "123-123");
    }

    #[test]
    fn engine_semantics_table() {
        let cases: &[(&str, u64, &str, Option<&str>)] = &[
            // literals and classes
            ("abc", 0, "xxabcxx", Some("abc")),
            ("[a-c]+", 0, "zzabcba", Some("abcba")),
            ("[^0-9]+", 0, "12ab34", Some("ab")),
            ("\\d{3}-\\d{2}", 0, "tel 555-12 end", Some("555-12")),
            ("[[:alpha:]]+", 0, "  abc123", Some("abc")),
            // quantifier shapes
            ("a+", 0, "baaa", Some("aaa")),
            ("a+?", 0, "baaa", Some("a")),
            ("a{2,3}", 0, "aaaa", Some("aaa")),
            ("ab*c", 0, "ac", Some("ac")),
            ("colou?r", 0, "color colour", Some("color")),
            // groups and alternation
            ("(ab)+", 0, "xababy", Some("abab")),
            ("cat|dog", 0, "a dog here", Some("dog")),
            ("(?:foo|bar)baz", 0, "barbaz", Some("barbaz")),
            ("(?<year>\\d{4})", 0, "in 2026 ok", Some("2026")),
            // anchors
            ("^ab", 0, "xab", None),
            ("^ab", 0, "abc", Some("ab")),
            ("b$", 0, "ab", Some("b")),
            ("b$", 0, "ab\n", Some("b")),
            ("(?m)^b", 0, "a\nb", Some("b")),
            ("\\Aab", 0, "ab", Some("ab")),
            // word boundaries
            ("\\bcat\\b", 0, "concat cat!", Some("cat")),
            ("\\Bcat", 0, "concat", Some("cat")),
            // backreference
            ("(\\w)\\1", 0, "abcc", Some("cc")),
            // lookaround
            ("foo(?=bar)", 0, "foobar", Some("foo")),
            ("foo(?=bar)", 0, "foobaz", None),
            ("foo(?!bar)", 0, "foobaz", Some("foo")),
            ("(?<=foo)bar", 0, "foobar", Some("bar")),
            ("(?<!foo)bar", 0, "bazbar", Some("bar")),
            ("(?<!foo)bar", 0, "foobar", None),
            // flags
            ("(?i)hello", 0, "HeLLo", Some("HeLLo")),
            ("(?i:abc)d", 0, "ABCd", Some("ABCd")),
            ("(?s)a.b", 0, "a\nb", Some("a\nb")),
            ("a.b", 0, "a\nb", None),
            ("(?x) a b # comment\n c", 0, "zzabc", Some("abc")),
            // options
            ("a b", OPT_ALLOW_COMMENTS_AND_WHITESPACE, "zabz", Some("ab")),
            ("a.c", OPT_IGNORE_METACHARACTERS, "xa.cx", Some("a.c")),
            ("abc", OPT_IGNORE_METACHARACTERS, "abc", Some("abc")),
            ("[a-z]+", OPT_CASE_INSENSITIVE, "ABC", Some("ABC")),
            ("^b", OPT_ANCHORS_MATCH_LINES, "a\nb", Some("b")),
            ("a.b", OPT_DOT_MATCHES_LINE_SEPARATORS, "a\nb", Some("a\nb")),
            // Unicode character classes, as Apple's syntax table defines them
            (
                "\\d+",
                0,
                "\u{661}\u{662}\u{663}",
                Some("\u{661}\u{662}\u{663}"),
            ),
            ("\\w+", 0, "h\u{e9}llo!", Some("h\u{e9}llo")),
            ("[^\\w]+", 0, "h\u{e9}llo!!", Some("!!")),
            ("\\s", 0, "a\u{a0}b", Some("\u{a0}")),
            ("\\b\u{e9}te\\b", 0, "l'\u{e9}te", Some("\u{e9}te")),
            ("[\\d]+", 0, "x42", Some("42")),
            // possessive quantifiers commit and never retry
            ("a*+a", 0, "aaa", None),
            ("a*a", 0, "aaa", Some("aaa")),
            ("a{2,3}+b", 0, "aaab", Some("aaab")),
            ("\\d++x", 0, "12x", Some("12x")),
            // free-format comment
            ("a(?# this is ignored)b", 0, "xab", Some("ab")),
            // no match
            ("xyz", 0, "abc", None),
        ];
        for (pattern, options, text, expected) in cases {
            assert_eq!(
                engine_first(pattern, *options, text).as_deref(),
                *expected,
                "pattern {pattern:?} options {options} text {text:?}"
            );
        }
    }

    #[test]
    fn escape_forms() {
        // Apple's table: \xhh, \u hhhh, \U hhhhhhhh, \0ooo, \cX, \a, \e.
        assert_eq!(engine_first("\\x41", 0, "A").as_deref(), Some("A"));
        assert_eq!(engine_first("\\u0041", 0, "A").as_deref(), Some("A"));
        assert_eq!(engine_first("\\U00000041", 0, "A").as_deref(), Some("A"));
        assert_eq!(engine_first("\\0101", 0, "A").as_deref(), Some("A"));
        assert_eq!(
            engine_first("\\x{1f600}", 0, "\u{1f600}").as_deref(),
            Some("\u{1f600}")
        );
        assert_eq!(engine_first("\\cA", 0, "\u{1}").as_deref(), Some("\u{1}"));
        assert_eq!(engine_first("\\a", 0, "\u{7}").as_deref(), Some("\u{7}"));
        assert_eq!(engine_first("\\e", 0, "\u{1b}").as_deref(), Some("\u{1b}"));
        // A back reference is \1..\9; a leading zero is octal only.
        assert!(compile_pattern("\\01", 0).is_ok());
        // \U needs exactly eight digits.
        assert!(compile_pattern("\\U0041", 0).is_err());
    }

    #[test]
    fn unicode_property_classes() {
        assert_eq!(
            engine_first("\\p{L}+", 0, "12ab\u{e9}34").as_deref(),
            Some("ab\u{e9}")
        );
        assert_eq!(
            engine_first("\\p{Letter}+", 0, "ab1").as_deref(),
            Some("ab")
        );
        assert_eq!(engine_first("\\p{Lu}+", 0, "aBCd").as_deref(), Some("BC"));
        assert_eq!(engine_first("\\p{Ll}+", 0, "ABcdE").as_deref(), Some("cd"));
        assert_eq!(
            engine_first("\\p{Nd}+", 0, "x\u{661}\u{662}y").as_deref(),
            Some("\u{661}\u{662}")
        );
        assert_eq!(engine_first("\\P{L}+", 0, "ab12",).as_deref(), Some("12"));
        // Zs holds spaces only; a line separator is Zl, not Zs, and \s still
        // covers both, which is exactly Apple's [\t\n\f\r\p{Z}].
        assert_eq!(
            engine_first("\\p{Zs}", 0, "a\u{a0}b").as_deref(),
            Some("\u{a0}")
        );
        assert_eq!(engine_first("\\p{Zs}", 0, "a\u{2028}b"), None);
        assert_eq!(
            engine_first("\\s", 0, "a\u{2028}b").as_deref(),
            Some("\u{2028}")
        );
        assert_eq!(
            engine_first("\\p{White_Space}", 0, "a\u{2028}b").as_deref(),
            Some("\u{2028}")
        );
        // Inside a bracket class.
        assert_eq!(
            engine_first("[\\p{L}\\d]+", 0, " ab1-c2").as_deref(),
            Some("ab1")
        );
        // `gc=` prefixes and bare \pL are accepted; unknown properties are not.
        assert_eq!(engine_first("\\p{gc=Lu}+", 0, "aBC").as_deref(), Some("BC"));
        assert_eq!(engine_first("\\pL+", 0, "1ab").as_deref(), Some("ab"));
        let err = compile_pattern("\\p{Script=Greek}", 0).expect_err("script properties rejected");
        assert!(err.contains("unsupported Unicode property"), "{err}");
    }

    #[test]
    fn bounded_lookbehind_is_enforced() {
        // Fixed-length look-behind works, including several alternatives.
        assert_eq!(engine_first("(?<=ab|cd)e", 0, "cde").as_deref(), Some("e"));
        assert_eq!(
            engine_first("(?<=abc)def", 0, "abcdef").as_deref(),
            Some("def")
        );
        // Apple's rule: a look-behind length must be bounded.
        let err = compile_pattern("(?<=a*)b", 0).expect_err("unbounded look-behind rejected");
        assert!(err.contains("bounded"), "{err}");
        let err = compile_pattern("(?<=a+)b", 0).expect_err("unbounded look-behind rejected");
        assert!(err.contains("bounded"), "{err}");
        // A bounded repetition is legal.
        assert!(compile_pattern("(?<=a{1,3})b", 0).is_ok());
        // Atomic groups are refused explicitly rather than mis-parsed.
        assert!(compile_pattern("(?>ab)c", 0).is_err());
    }

    #[test]
    fn ranges_are_utf16_based() {
        let mut g = state();
        let r = re(&mut g, ".", 0);
        let text = "a\u{1f600}b";
        let t = g.ns_string(text.to_string());
        let array = match instance_message(
            &mut g,
            r,
            "matchesInString:options:range:",
            &[r, 0, t, 0, 0, utf16_len(text), 0, 0],
        ) {
            Some(StubOutcome::Return(id)) => id,
            other => panic!("matches failed: {other:?}"),
        };
        let ids = g.arrays.get(&array).cloned().expect("results");
        let ranges: Vec<(u64, u64)> = ids
            .iter()
            .map(|id| {
                pair_result(instance_message(
                    &mut g,
                    *id,
                    "range",
                    &[*id, 0, 0, 0, 0, 0, 0, 0],
                ))
            })
            .collect();
        // The emoji is one character but two UTF-16 units.
        assert_eq!(ranges, vec![(0, 1), (1, 2), (3, 1)]);
        assert_eq!(slice_utf16(text, 1, 2), "\u{1f600}");
    }

    #[test]
    fn search_range_limits_the_match() {
        let mut g = state();
        let r = re(&mut g, "\\d+", 0);
        let text = "12 34 56";
        let t = g.ns_string(text.to_string());
        // Only search units 3..=4, which is "34".
        assert_eq!(
            pair_result(instance_message(
                &mut g,
                r,
                "rangeOfFirstMatchInString:options:range:",
                &[r, 0, t, 0, 3, 2, 0, 0]
            )),
            (3, 2)
        );
        // A region that starts mid-number cannot extend left of the region:
        // the match begins at the region start and covers one digit.
        assert_eq!(
            pair_result(instance_message(
                &mut g,
                r,
                "rangeOfFirstMatchInString:options:range:",
                &[r, 0, t, 0, 1, 2, 0, 0]
            )),
            (1, 1)
        );
    }

    #[test]
    fn anchored_matching_option_only_matches_at_region_start() {
        let mut g = state();
        let r = re(&mut g, "\\d+", 0);
        let text = "ab12";
        let t = g.ns_string(text.to_string());
        assert_eq!(
            pair_result(instance_message(
                &mut g,
                r,
                "rangeOfFirstMatchInString:options:range:",
                &[r, 0, t, MATCH_ANCHORED, 0, 4, 0, 0]
            )),
            (NS_NOT_FOUND, 0)
        );
        assert_eq!(
            pair_result(instance_message(
                &mut g,
                r,
                "rangeOfFirstMatchInString:options:range:",
                &[r, 0, t, 0, 0, 4, 0, 0]
            )),
            (2, 2)
        );
    }

    #[test]
    fn unsupported_paths_log_a_ranked_missing_api_line() {
        let mut g = state();
        let r = re(&mut g, "a", 0);
        let t = g.ns_string("aaa".to_string());
        // Block-based enumeration has no guest block invoke here.
        assert_eq!(
            instance_message(
                &mut g,
                r,
                "enumerateMatchesInString:options:range:usingBlock:",
                &[r, 0, t, 0, 0, 3, 0, 0]
            ),
            Some(StubOutcome::Return(0))
        );
        let ranked = missing_api_ranked();
        let entry = ranked
            .iter()
            .find(|(name, _, _)| name.contains("enumerateMatchesInString"))
            .expect("enumeration gap must be recorded");
        assert_eq!(entry.1, 1, "one call recorded");
        assert_eq!(entry.2, "guest-block-invoke-unsupported");

        // A second call raises the count, which reorders the ranking.
        instance_message(
            &mut g,
            r,
            "enumerateMatchesInString:options:range:usingBlock:",
            &[r, 0, t, 0, 0, 3, 0, 0],
        );
        let ranked = missing_api_ranked();
        assert_eq!(ranked[0].0, entry.0, "most-called gap ranks first");
        assert_eq!(ranked[0].1, 2);

        // Unsupported pattern syntax is rejected and recorded, not guessed.
        // A Unicode property the engine cannot evaluate as a predicate is named
        // in the ranked line rather than being treated as a literal.
        let pid = g.ns_string("\\p{Script=Greek}+".to_string());
        assert_eq!(
            class_message(
                &mut g,
                "NSRegularExpression",
                "regularExpressionWithPattern:options:error:",
                &[0, 0, pid, 0, 0, 0, 0, 0]
            ),
            Some(StubOutcome::Return(0))
        );
        assert!(missing_api_ranked()
            .iter()
            .any(|(name, _, _)| name.contains("Unicode property class")));
    }
}
