//! `NSURLQueryItem` value semantics and the query-string encoding that makes
//! query items observable.
//!
//! Documented behaviour implemented here:
//!
//! * A query item is "an object representing a single name/value pair for an
//!   item in the query portion of a URL". `name` and `value` are stored as
//!   given and are NOT percent-encoded: Apple states that assigning query
//!   items to `NSURLComponents` "automatically encodes the name and value
//!   properties, [so] you should not percent-encode these strings".
//! * Parsing a query keeps document order, and names need not be unique
//!   ("a name may appear more than once in a single query string").
//! * `&&`, a leading `&` or a trailing `&` produce "a `URLQueryItem` with a
//!   zero-length name and a nil value".
//! * A pair with no `=` yields the pair text as the name and a nil value; a
//!   pair with nothing before the `=` yields a zero-length name.
//! * RFC 3986 leaves query encoding partly unspecified and Apple's own note
//!   warns that `+` is ambiguous (W3C treats it as a space, RFC 3339 date
//!   offsets need it literally). This module therefore encodes every byte
//!   outside the unreserved set as `%XX` — which RFC 3986 always permits —
//!   and decodes `+` as a literal plus, never as a space, so a round trip is
//!   lossless in both directions.
//!
//! Time-free, allocation-light, and unaware of any particular app.
#![allow(dead_code)]

use super::{FrameworkState, GuestMemory, StubOutcome};
use wineglass_runtime::stubs::StubArgs;

/// One query item: `name` is never nil in the Objective-C API, an absent value
/// is a nil `value`.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct QueryItem {
    name: String,
    value: Option<String>,
}

impl QueryItem {
    /// `+queryItemWithName:value:` / `-initWithName:value:`. The strings are
    /// stored verbatim; percent-encoding happens when a query is composed.
    pub fn new(name: &str, value: Option<&str>) -> Self {
        Self {
            name: name.to_string(),
            value: value.map(str::to_string),
        }
    }

    /// `name`. "This string is not percent-encoded."
    pub fn name(&self) -> &str {
        &self.name
    }

    /// `value`, or nil when the pair carried no `=`.
    pub fn value(&self) -> Option<&str> {
        self.value.as_deref()
    }

    /// Query items are immutable value objects, so `copy` is an equality
    /// preserving clone and `isEqual:` compares both components (nil value
    /// equals nil value).
    pub fn is_equal(&self, other: &Self) -> bool {
        self == other
    }
}

const UNRESERVED: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~";

/// Percent-encode every byte outside the RFC 3986 unreserved set. Encoding more
/// than strictly necessary is always valid, whereas leaving `+` or `&` alone
/// would change how a peer interprets the query.
pub fn percent_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.as_bytes() {
        if UNRESERVED.contains(byte) {
            out.push(*byte as char);
        } else {
            out.push('%');
            out.push_str(&format!("{byte:02X}"));
        }
    }
    out
}

/// Percent-decode `%XX` runs as UTF-8. A `%` that does not start a valid escape
/// stays literal instead of failing: a malformed query from a server must not
/// lose the rest of the value. Invalid UTF-8 becomes U+FFFD rather than an
/// error, so no input can abort a guest.
pub fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if let Some((hi, lo)) = bytes.get(i + 1).zip(bytes.get(i + 2)) {
                if let (Some(hi), Some(lo)) = (hex_value(*hi), hex_value(*lo)) {
                    out.push(hi << 4 | lo);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// `NSURLComponents.queryItems` setter, i.e. the query string a list of items
/// composes into. A nil value contributes just the encoded name.
pub fn compose_query(items: &[QueryItem]) -> String {
    let mut out = String::new();
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push('&');
        }
        out.push_str(&percent_encode(item.name()));
        if let Some(value) = item.value() {
            out.push('=');
            out.push_str(&percent_encode(value));
        }
    }
    out
}

/// `NSURLComponents.queryItems` getter: split on `&`, decode each name and
/// value, keep document order and duplicate names, and follow Apple's rules for
/// empty pairs and pairs without `=`.
pub fn parse_query(query: &str) -> Vec<QueryItem> {
    if query.is_empty() {
        return Vec::new();
    }
    query
        .split('&')
        .map(|pair| match pair.split_once('=') {
            Some((name, value)) => {
                QueryItem::new(&percent_decode(name), Some(&percent_decode(value)))
            }
            None => QueryItem::new(&percent_decode(pair), None),
        })
        .collect()
}

/// Ranked accounting for `NSURLQueryItem` entry points this module does not
/// implement, so a later decision about what to model is driven by measured
/// call counts instead of guesswork.
#[derive(Debug, Default)]
pub struct MissingLog {
    counts: std::collections::BTreeMap<String, u64>,
}

impl MissingLog {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns a log line on the first hit and every 64th hit afterwards.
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
            "[NSURLQueryItem:missing] rank={rank}/{} {symbol} calls={calls} impact={calls} total_unsupported_calls={total} default=nil",
            ranked.len()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn factory_stores_name_and_value_without_percent_encoding() {
        let item = QueryItem::new("q", Some("hello world&amp"));
        assert_eq!(item.name(), "q");
        // Apple: "you should not percent-encode these strings" — stored raw.
        assert_eq!(item.value(), Some("hello world&amp"));
        let nil_value = QueryItem::new("flag", None);
        assert_eq!(nil_value.value(), None);
        let empty = QueryItem::new("", None);
        assert_eq!(empty.name(), "");
    }

    #[test]
    fn name_and_value_report_the_stored_strings() {
        // Example straight from Apple's docs: ?q=iPad has name "q", value "iPad".
        let item = QueryItem::new("q", Some("iPad"));
        assert_eq!((item.name(), item.value()), ("q", Some("iPad")));
    }

    #[test]
    fn equality_and_copy_compare_both_components() {
        let a = QueryItem::new("page", Some("2"));
        let b = QueryItem::new("page", Some("2"));
        let c = QueryItem::new("page", None);
        assert!(a.is_equal(&b));
        assert!(!a.is_equal(&c));
        assert_eq!(a.clone(), a);
        assert!(QueryItem::new("x", None).is_equal(&QueryItem::new("x", None)));
        assert!(!QueryItem::new("x", Some("")).is_equal(&QueryItem::new("x", None)));
    }

    #[test]
    fn percent_encoding_escapes_delimiters_spaces_plus_and_non_ascii() {
        assert_eq!(percent_encode("a b"), "a%20b");
        // A literal plus must not travel as `+`, which peers may read as a space.
        assert_eq!(
            percent_encode("2013-12-31T14:00:00+00:00"),
            "2013-12-31T14%3A00%3A00%2B00%3A00"
        );
        assert_eq!(percent_encode("a&b=c"), "a%26b%3Dc");
        assert_eq!(percent_encode("Q&A/1"), "Q%26A%2F1");
        assert_eq!(percent_encode("~-._"), "~-._");
        assert_eq!(percent_encode("é"), "%C3%A9");
    }

    #[test]
    fn percent_decoding_is_lossless_and_forgives_malformed_input() {
        assert_eq!(percent_decode("a%20b"), "a b");
        assert_eq!(percent_decode("%C3%A9"), "é");
        assert_eq!(percent_decode("a%2Bb"), "a+b");
        // `+` is a literal plus, never a space (RFC 3986 / RFC 3339 offsets).
        assert_eq!(percent_decode("a+b"), "a+b");
        // Truncated and non-hex escapes stay as written.
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("100%2"), "100%2");
        assert_eq!(percent_decode("100%zz"), "100%zz");
        // Invalid UTF-8 becomes U+FFFD instead of aborting.
        assert_eq!(percent_decode("%FF"), "\u{fffd}");
    }

    #[test]
    fn composing_query_items_encodes_each_name_and_value_and_keeps_order() {
        let items = [
            QueryItem::new("q", Some("select * from t where x = \"A\"")),
            QueryItem::new("Size", Some("Large")),
            QueryItem::new("flag", None),
            QueryItem::new("empty", Some("")),
        ];
        let query = compose_query(&items);
        assert_eq!(
            query,
            "q=select%20%2A%20from%20t%20where%20x%20%3D%20%22A%22&Size=Large&flag&empty="
        );
        assert_eq!(compose_query(&[]), "");
    }

    #[test]
    fn parsing_keeps_order_duplicates_and_decodes_names_and_values() {
        let items = parse_query("q=iPad&q=iPhone&x=a%20b&y=a%2Bb&z=a+b");
        assert_eq!(items.len(), 5);
        assert_eq!((items[0].name(), items[0].value()), ("q", Some("iPad")));
        assert_eq!((items[1].name(), items[1].value()), ("q", Some("iPhone")));
        assert_eq!(items[2].value(), Some("a b"));
        assert_eq!(items[3].value(), Some("a+b"));
        // Literal plus stays a plus, so the RFC 3339 case survives.
        assert_eq!(items[4].value(), Some("a+b"));
        assert!(parse_query("").is_empty());
    }

    #[test]
    fn parsing_follows_the_documented_empty_and_equals_sign_rules() {
        // "&&", leading and trailing '&' each give a zero-length name, nil value.
        let empty_pairs = parse_query("&&");
        assert_eq!(empty_pairs.len(), 3);
        for item in &empty_pairs {
            assert_eq!(item.name(), "");
            assert_eq!(item.value(), None);
        }
        assert_eq!(parse_query("a=1&").len(), 2);
        assert_eq!(parse_query("&a=1").len(), 2);
        // No '=': the whole pair is the name, value is nil.
        let bare = parse_query("plain");
        assert_eq!((bare[0].name(), bare[0].value()), ("plain", None));
        // Nothing before '=': zero-length name.
        let leading_equals = parse_query("=value");
        assert_eq!(
            (leading_equals[0].name(), leading_equals[0].value()),
            ("", Some("value"))
        );
        // Trailing '=' with nothing after it is an empty value, not nil.
        let trailing_equals = parse_query("name=");
        assert_eq!(
            (trailing_equals[0].name(), trailing_equals[0].value()),
            ("name", Some(""))
        );
    }

    #[test]
    fn encode_then_parse_round_trips_every_pair() {
        let items = vec![
            QueryItem::new("q", Some("a b+c&d=e")),
            QueryItem::new("unicode", Some("héllo ☃")),
            QueryItem::new("flag", None),
            QueryItem::new("", Some("nameless")),
        ];
        let query = compose_query(&items);
        assert_eq!(parse_query(&query), items);
    }

    #[test]
    fn unsupported_entry_points_log_one_ranked_line() {
        let mut log = MissingLog::new();
        let line = log
            .note("NSURLQueryItem -initWithCoder:")
            .expect("first hit logs");
        assert!(line.contains("rank=1/1"), "{line}");
        assert!(line.contains("default=nil"));
        for _ in 0..10 {
            assert!(log.note("NSURLQueryItem -initWithCoder:").is_none());
        }
        let second = log
            .note("NSURLQueryItem -encodeWithCoder:")
            .expect("first hit logs");
        assert!(second.contains("rank=2/2"), "{second}");
    }
}

pub(super) fn class_message(
    g: &mut FrameworkState,
    class: &str,
    name: &str,
    a: &StubArgs,
    _mem: &GuestMemory,
) -> Option<StubOutcome> {
    if class != "NSURLQueryItem" || name != "queryItemWithName:value:" {
        return None;
    }
    let item_name = g
        .get_string(a.args[2])
        .map(str::to_owned)
        .unwrap_or_default();
    let item_value = g.get_string(a.args[3]).map(str::to_owned);
    let id = g.objc.alloc_object("NSURLQueryItem");
    g.query_items
        .insert(id, QueryItem::new(&item_name, item_value.as_deref()));
    Some(StubOutcome::Return(id))
}

pub(super) fn instance_message(
    g: &mut FrameworkState,
    object: u64,
    name: &str,
    a: &StubArgs,
) -> Option<StubOutcome> {
    if g.objc.object_class(object) != Some("NSURLQueryItem") {
        return None;
    }
    let item = g.query_items.get(&object).cloned()?;
    match name {
        "initWithName:value:" => {
            let item_name = g
                .get_string(a.args[2])
                .map(str::to_owned)
                .unwrap_or_default();
            let item_value = g.get_string(a.args[3]).map(str::to_owned);
            let updated = QueryItem::new(&item_name, item_value.as_deref());
            g.query_items.insert(object, updated);
            Some(StubOutcome::Return(object))
        }
        "name" => {
            let text = item.name().to_string();
            Some(StubOutcome::Return(g.ns_string(text)))
        }
        "value" => match item.value() {
            Some(text) => {
                let text = text.to_string();
                Some(StubOutcome::Return(g.ns_string(text)))
            }
            None => Some(StubOutcome::Return(0)),
        },
        "copy" => {
            let id = g.objc.alloc_object("NSURLQueryItem");
            g.query_items.insert(id, item);
            Some(StubOutcome::Return(id))
        }
        "isEqual:" => {
            let equal = g
                .query_items
                .get(&a.args[2])
                .is_some_and(|other| item.is_equal(other));
            Some(StubOutcome::Return(equal as u64))
        }
        _ => None,
    }
}
