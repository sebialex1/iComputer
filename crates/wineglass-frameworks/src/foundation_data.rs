//! Bounded NSString/NSData public adapters. No knowledge of app data formats.
use super::{bundle_file_manager, FrameworkState};
use std::borrow::Cow;
use std::collections::HashMap;
use wineglass_runtime::memory::PAGE_SIZE;
use wineglass_runtime::{stubs::StubArgs, GuestMemory};

const MAX_TEXT: usize = 1024 * 1024;
const MAX_BYTE_VIEWS: usize = 4096;
const MAX_BYTE_MAPPINGS: u64 = 64 * 1024 * 1024;

// Public NSStringEncoding values used by the supported conversions.
const ASCII: u64 = 1;
const UTF8: u64 = 4;
const ISO_LATIN_1: u64 = 5;

fn string_value<'a>(
    state: &'a FrameworkState,
    object: u64,
    args: &StubArgs,
    memory: &GuestMemory,
) -> Option<Cow<'a, str>> {
    if let Some(class) = state.objc.object_class(object) {
        if !state.objc.is_subclass_of(class, "NSString") {
            return None;
        }
        let text = state.get_string(object)?;
        return (text.len() <= MAX_TEXT).then_some(Cow::Borrowed(text));
    }
    // Reuse the validated, bounded bridge for guest constant CFStrings. Do
    // not treat arbitrary object pointers as C strings.
    bundle_file_manager::path_string(state, args, memory, object)
}

pub(super) fn copy_string(
    state: &mut FrameworkState,
    args: &StubArgs,
    memory: &GuestMemory,
) -> u64 {
    let Some(text) = string_value(state, args.args[2], args, memory).map(Cow::into_owned) else {
        return 0;
    };
    state.ns_string(text)
}

pub(super) fn encode_string(
    state: &mut FrameworkState,
    args: &StubArgs,
    memory: &GuestMemory,
) -> u64 {
    let Some(text) = string_value(state, args.args[0], args, memory) else {
        return 0;
    };
    let bytes = match args.args[2] {
        UTF8 => Some(text.as_bytes().to_vec()),
        ASCII if text.is_ascii() => Some(text.as_bytes().to_vec()),
        ISO_LATIN_1 => text
            .chars()
            .map(|ch| u8::try_from(u32::from(ch)).ok())
            .collect(),
        _ => None,
    };
    let Some(bytes) = bytes else { return 0 };
    let data = state.objc.alloc_object("NSData");
    state.data_blobs.insert(data, bytes);
    data
}

/// Stable guest addresses for immutable NSData values. Objects currently live
/// until the guest closes; releasing or reusing addresses early would break
/// the public bytes pointer contract. Runtime memory and mappings are capped.
#[derive(Debug, Clone, Default)]
pub(super) struct ByteViews {
    address: HashMap<u64, u64>,
    mapped: u64,
}

impl ByteViews {
    pub(super) fn address(&mut self, data: u64, bytes: &[u8], memory: &mut GuestMemory) -> u64 {
        if bytes.is_empty() {
            return 0;
        }
        if let Some(&address) = self.address.get(&data) {
            return address;
        }
        let needed = (bytes.len() as u64).saturating_add(PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
        let Some(total) = self.mapped.checked_add(needed) else {
            return 0;
        };
        if self.address.len() >= MAX_BYTE_VIEWS || total > MAX_BYTE_MAPPINGS {
            return 0;
        }
        let Some(address) = memory.allocate_scratch(needed) else {
            return 0;
        };
        if memory.write_bytes(address, bytes).is_err() {
            memory.release_scratch(address);
            return 0;
        }
        self.mapped = total;
        self.address.insert(data, address);
        address
    }
}

// ---- Pure NSString/NSData helpers (UTF-16 semantics) -----------------------
// NSString indices and lengths are UTF-16 code units. These helpers let the
// dispatcher in lib.rs answer length/substring/range queries without the
// UTF-8 byte-length mistake. They are not wired yet (see agent log).

/// NSString `length`: UTF-16 code units (non-BMP scalars count as 2).
#[allow(dead_code)]
pub(super) fn utf16_len(s: &str) -> usize {
    if s.is_ascii() {
        return s.len();
    }
    s.chars().map(char::len_utf16).sum()
}

/// Byte offset in `s` for a UTF-16 offset; None if past the end or inside a
/// surrogate pair.
fn byte_offset(s: &str, utf16: usize) -> Option<usize> {
    if s.is_ascii() {
        return (utf16 <= s.len()).then_some(utf16);
    }
    let mut units = 0;
    for (i, ch) in s.char_indices() {
        if units == utf16 {
            return Some(i);
        }
        if units > utf16 {
            return None;
        }
        units += ch.len_utf16();
    }
    (units == utf16).then_some(s.len())
}

/// `substringWithRange:`; None means NSRangeException.
#[allow(dead_code)]
pub(super) fn substring(s: &str, loc: usize, len: usize) -> Option<&str> {
    let end = loc.checked_add(len)?;
    let a = byte_offset(s, loc)?;
    let b = byte_offset(s, end)?;
    s.get(a..b)
}

#[allow(dead_code)]
#[derive(Clone, Copy, Default)]
pub(super) struct CompareOptions {
    pub case_insensitive: bool, // NSCaseInsensitiveSearch = 1
    pub literal: bool,          // NSLiteralSearch = 2
    pub backwards: bool,        // NSBackwardsSearch = 4
    pub anchored: bool,         // NSAnchoredSearch = 8
    pub numeric: bool,          // NSNumericSearch = 64
}

impl CompareOptions {
    #[allow(dead_code)]
    pub(super) fn from_bits(bits: u64) -> Self {
        Self {
            case_insensitive: bits & 1 != 0,
            literal: bits & 2 != 0,
            backwards: bits & 4 != 0,
            anchored: bits & 8 != 0,
            numeric: bits & 64 != 0,
        }
    }
}

fn fold(s: &str, opts: CompareOptions) -> Vec<char> {
    if opts.case_insensitive {
        s.chars().flat_map(char::to_lowercase).collect()
    } else {
        s.chars().collect()
    }
}

/// `rangeOfString:options:` as (location, length) in UTF-16 units.
/// Empty needle => None (Foundation returns NSNotFound).
#[allow(dead_code)]
pub(super) fn range_of(hay: &str, needle: &str, opts: CompareOptions) -> Option<(usize, usize)> {
    if needle.is_empty() {
        return None;
    }
    if !opts.case_insensitive {
        let found = if opts.anchored {
            if opts.backwards {
                hay.ends_with(needle).then(|| hay.len() - needle.len())
            } else {
                hay.starts_with(needle).then_some(0)
            }
        } else if opts.backwards {
            hay.rfind(needle)
        } else {
            hay.find(needle)
        }?;
        let loc = utf16_len(&hay[..found]);
        return Some((loc, utf16_len(needle)));
    }
    // Case-insensitive: compare per char, report in UTF-16 units of the
    // original text (assumes 1:1 lowercase mapping for matched chars).
    let h: Vec<char> = hay.chars().collect();
    let n = fold(needle, opts);
    if n.len() > h.len() {
        return None;
    }
    let lower = |c: char| c.to_lowercase().next().unwrap_or(c);
    let matches_at = |i: usize| n.iter().enumerate().all(|(k, &c)| lower(h[i + k]) == c);
    let last = h.len() - n.len();
    let start = if opts.anchored {
        if opts.backwards {
            last
        } else {
            0
        }
    } else {
        usize::MAX
    };
    let idx = if opts.anchored {
        matches_at(start).then_some(start)
    } else if opts.backwards {
        (0..=last).rev().find(|&i| matches_at(i))
    } else {
        (0..=last).find(|&i| matches_at(i))
    }?;
    let loc: usize = h[..idx].iter().map(|c| c.len_utf16()).sum();
    let len: usize = h[idx..idx + n.len()].iter().map(|c| c.len_utf16()).sum();
    Some((loc, len))
}

#[allow(dead_code)]
pub(super) fn has_prefix(s: &str, p: &str) -> bool {
    s.starts_with(p)
}

#[allow(dead_code)]
pub(super) fn has_suffix(s: &str, p: &str) -> bool {
    s.ends_with(p)
}

/// `componentsSeparatedByString:`; empty separator raises in Foundation, so
/// None here.
#[allow(dead_code)]
pub(super) fn components<'a>(s: &'a str, sep: &str) -> Option<Vec<&'a str>> {
    (!sep.is_empty()).then(|| s.split(sep).collect())
}

/// `compare:options:` => -1/0/1 (NSOrderedAscending/Same/Descending).
#[allow(dead_code)]
pub(super) fn compare(a: &str, b: &str, opts: CompareOptions) -> i64 {
    use std::cmp::Ordering;
    let ord = if opts.numeric {
        numeric_cmp(&fold(a, opts), &fold(b, opts))
    } else if opts.case_insensitive {
        fold(a, opts).cmp(&fold(b, opts))
    } else {
        // Foundation orders by UTF-16 code units.
        a.encode_utf16().cmp(b.encode_utf16())
    };
    match ord {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    }
}

fn numeric_cmp(a: &[char], b: &[char]) -> std::cmp::Ordering {
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if a[i].is_ascii_digit() && b[j].is_ascii_digit() {
            let si = i;
            while i < a.len() && a[i].is_ascii_digit() {
                i += 1;
            }
            let sj = j;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            let na: String = a[si..i].iter().collect::<String>();
            let nb: String = b[sj..j].iter().collect::<String>();
            let (na, nb) = (na.trim_start_matches('0'), nb.trim_start_matches('0'));
            let o = na.len().cmp(&nb.len()).then_with(|| na.cmp(nb));
            if o != std::cmp::Ordering::Equal {
                return o;
            }
        } else {
            let o = a[i].cmp(&b[j]);
            if o != std::cmp::Ordering::Equal {
                return o;
            }
            i += 1;
            j += 1;
        }
    }
    (a.len() - i).cmp(&(b.len() - j))
}

/// Encodes per NSStringEncoding: UTF-16 variants (10 = UTF16 with BOM,
/// 0x90000100 = UTF16LE, 0x94000100 = UTF16BE), UTF-8, ASCII, Latin1.
/// Lossy conversion is not performed; unrepresentable => None.
#[allow(dead_code)]
pub(super) fn encode(text: &str, encoding: u64) -> Option<Vec<u8>> {
    match encoding {
        UTF8 => Some(text.as_bytes().to_vec()),
        ASCII => text.is_ascii().then(|| text.as_bytes().to_vec()),
        ISO_LATIN_1 => text
            .chars()
            .map(|c| u8::try_from(u32::from(c)).ok())
            .collect(),
        10 => {
            let mut v = vec![0xff, 0xfe];
            v.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
            Some(v)
        }
        0x9000_0100 => Some(text.encode_utf16().flat_map(u16::to_le_bytes).collect()),
        0x9400_0100 => Some(text.encode_utf16().flat_map(u16::to_be_bytes).collect()),
        _ => None,
    }
}

#[allow(dead_code)]
pub(super) fn decode(bytes: &[u8], encoding: u64) -> Option<String> {
    match encoding {
        UTF8 => std::str::from_utf8(bytes).ok().map(str::to_owned),
        ASCII => bytes
            .is_ascii()
            .then(|| bytes.iter().map(|&b| b as char).collect()),
        ISO_LATIN_1 => Some(bytes.iter().map(|&b| b as char).collect()),
        10 | 0x9000_0100 | 0x9400_0100 => {
            let (mut big, mut body) = (encoding == 0x9400_0100, bytes);
            if encoding == 10 {
                match body {
                    [0xff, 0xfe, rest @ ..] => body = rest,
                    [0xfe, 0xff, rest @ ..] => {
                        big = true;
                        body = rest
                    }
                    _ => {}
                }
            }
            if body.len() % 2 != 0 {
                return None;
            }
            let units = body.chunks_exact(2).map(|c| {
                if big {
                    u16::from_be_bytes([c[0], c[1]])
                } else {
                    u16::from_le_bytes([c[0], c[1]])
                }
            });
            char::decode_utf16(units)
                .collect::<Result<String, _>>()
                .ok()
        }
        _ => None,
    }
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

#[allow(dead_code)]
pub(super) fn base64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for k in 0..4 {
            if k <= c.len() {
                out.push(B64[(n >> (18 - 6 * k) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Decodes base64; whitespace is skipped when `ignore_whitespace`
/// (NSDataBase64DecodingIgnoreUnknownCharacters is a superset: skips all
/// non-alphabet bytes). Strict mode rejects them. Padding optional.
#[allow(dead_code)]
pub(super) fn base64_decode(text: &str, ignore_unknown: bool) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let (mut acc, mut bits, mut pad) = (0u32, 0, 0);
    for b in text.bytes() {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => {
                pad += 1;
                continue;
            }
            _ if ignore_unknown => continue,
            _ => return None,
        };
        if pad > 0 {
            return None;
        }
        acc = acc << 6 | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    (bits != 6).then_some(out)
}

/// `subdataWithRange:`; None => NSRangeException.
#[allow(dead_code)]
pub(super) fn subdata(data: &[u8], loc: usize, len: usize) -> Option<&[u8]> {
    data.get(loc..loc.checked_add(len)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_length_counts_non_bmp_as_two() {
        assert_eq!(utf16_len("abc"), 3);
        assert_eq!(utf16_len("a\u{e9}"), 2);
        assert_eq!(utf16_len("\u{1F600}"), 2);
        assert_eq!(utf16_len("a\u{1F600}b"), 4);
    }

    #[test]
    fn substring_uses_utf16_offsets_and_rejects_split_surrogates() {
        let s = "a\u{1F600}b";
        assert_eq!(substring(s, 1, 2), Some("\u{1F600}"));
        assert_eq!(substring(s, 3, 1), Some("b"));
        assert_eq!(substring(s, 2, 1), None);
        assert_eq!(substring(s, 0, 5), None);
        assert_eq!(substring(s, 4, 0), Some(""));
    }

    #[test]
    fn range_of_options() {
        let none = CompareOptions::default();
        let ci = CompareOptions::from_bits(1);
        assert_eq!(range_of("a\u{1F600}bcb", "b", none), Some((3, 1)));
        assert_eq!(
            range_of("a\u{1F600}bcb", "b", CompareOptions::from_bits(4)),
            Some((5, 1))
        );
        assert_eq!(range_of("Hello", "LL", ci), Some((2, 2)));
        assert_eq!(range_of("Hello", "LL", none), None);
        assert_eq!(
            range_of("Hello", "he", CompareOptions::from_bits(9)),
            Some((0, 2))
        );
        assert_eq!(range_of("Hello", "lo", CompareOptions::from_bits(8)), None);
        assert_eq!(
            range_of("Hello", "LO", CompareOptions::from_bits(13)),
            Some((3, 2))
        );
        assert_eq!(range_of("Hello", "", none), None);
    }

    #[test]
    fn compare_and_components() {
        let none = CompareOptions::default();
        assert_eq!(compare("a", "b", none), -1);
        assert_eq!(compare("B", "a", none), -1);
        assert_eq!(compare("B", "a", CompareOptions::from_bits(1)), 1);
        assert_eq!(compare("file10", "file9", CompareOptions::from_bits(64)), 1);
        assert_eq!(compare("file10", "file9", none), -1);
        assert_eq!(compare("a", "a", none), 0);
        assert_eq!(components("a,b,,c", ","), Some(vec!["a", "b", "", "c"]));
        assert_eq!(components("abc", ""), None);
        assert_eq!(components("", ","), Some(vec![""]));
        assert!(has_prefix("abc", "ab") && has_suffix("abc", "bc") && has_prefix("abc", ""));
    }

    #[test]
    fn encodings_round_trip() {
        assert_eq!(encode("h\u{e9}", ISO_LATIN_1), Some(vec![b'h', 0xe9]));
        assert_eq!(encode("\u{20ac}", ISO_LATIN_1), None);
        assert_eq!(encode("\u{e9}", ASCII), None);
        assert_eq!(encode("a\u{1F600}", 0x9000_0100).unwrap().len(), 6);
        assert_eq!(encode("a", 10), Some(vec![0xff, 0xfe, b'a', 0]));
        assert_eq!(encode("a", 0x9400_0100), Some(vec![0, b'a']));
        for enc in [UTF8, 10, 0x9000_0100, 0x9400_0100] {
            let b = encode("x\u{1F600}\u{e9}", enc).unwrap();
            assert_eq!(decode(&b, enc).as_deref(), Some("x\u{1F600}\u{e9}"));
        }
        assert_eq!(decode(&[0xff], UTF8), None);
        assert_eq!(decode(&[0xff], ASCII), None);
        assert_eq!(decode(&[0xe9], ISO_LATIN_1).as_deref(), Some("\u{e9}"));
        assert_eq!(decode(&[0xfe, 0xff, 0, b'a'], 10).as_deref(), Some("a"));
    }

    #[test]
    fn base64_and_subdata() {
        for (raw, enc) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
        ] {
            assert_eq!(base64_encode(raw.as_bytes()), enc);
            assert_eq!(base64_decode(enc, false).unwrap(), raw.as_bytes());
        }
        assert_eq!(base64_decode("Zm9v\nYg==", false), None);
        assert_eq!(base64_decode("Zm9v\nYg==", true).unwrap(), b"foob");
        assert_eq!(base64_decode("Zg", false).unwrap(), b"f");
        assert_eq!(base64_decode("Z", false), None);
        assert_eq!(subdata(b"hello", 1, 3), Some(&b"ell"[..]));
        assert_eq!(subdata(b"hello", 4, 2), None);
        assert_eq!(subdata(b"hello", usize::MAX, 2), None);
    }

    #[test]
    #[ignore]
    fn bench_hot_ops() {
        let s = "hello wörld \u{1F600} ".repeat(50);
        let t = std::time::Instant::now();
        let mut n = 0;
        for _ in 0..20000 {
            n += utf16_len(&s) + range_of(&s, "zzz", CompareOptions::default()).is_some() as usize;
        }
        eprintln!("bench utf16_len+range_of x20000: {:?} ({n})", t.elapsed());
    }
}
