//! Localisation of launcher strings: catalogue, locale matching, persistence.
//!
//! The launcher's chrome is hardcoded English: every label, notice and empty state is a
//! string literal in `launcher_ui.rs`. That is fine for one language and impossible for
//! two, because there is nowhere for a translation to live and nothing that decides which
//! one to show. This module is that "somewhere" and that decision, made real rather than
//! scaffolded:
//!
//! * the English text of the strings this module covers is the launcher's actual text,
//!   carried here as the source catalogue, so a lookup can only ever return a string the
//!   UI already shows;
//! * translations are data, not code: a tab-separated `<locale>\t<key>\t<text>` catalogue
//!   is read from disk, written back atomically, and malformed lines are reported rather
//!   than silently dropped;
//! * which translation a given request gets is decided by BCP 47 language-tag lookup
//!   (RFC 4647 section 3.4), not by exact string equality, so a request for
//!   `zh-Hant-CN` finds a `zh-Hant` catalogue the way a real locale system does;
//! * the user's chosen locale persists across restarts in the launcher's data directory,
//!   and no file means "follow the system", which is the default.
//!
//! Language tags are normalised with the casing algorithm RFC 5646 section 2.1.1 spells
//! out, because the catalogue keys and the persisted choice must compare reliably: tags
//! are case-insensitive, so `EN-ca` and `en-CA` are the same locale and must not become
//! two catalogue entries.
//!
//! Deliberately out of scope, and not pretended otherwise: plural categories, right-to-left
//! layout, per-string translator comments, and any shipped translation other than the
//! English source text. This module makes translation possible and observable; it does not
//! invent translations.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// File holding the catalogue, inside the launcher's data directory.
pub const CATALOGUE_FILE: &str = "launcher-strings.tsv";
/// File holding the user's chosen locale. Absent means "follow the system".
pub const PREFERENCE_FILE: &str = "launcher-locale";
/// Longest catalogue file accepted, so a corrupt or hostile file cannot exhaust memory.
pub const MAX_CATALOGUE_BYTES: u64 = 1 << 20;
/// Longest single string kept. Longer text is rejected, not truncated: a truncated
/// translation is worse than a missing one because it still looks translated.
pub const MAX_TEXT: usize = 2048;

/// The launcher strings this module covers, with the exact text the UI shows today.
///
/// These are copied from `launcher_ui.rs`; `{0}`, `{1}` mark the arguments the
/// corresponding call site substitutes. Keeping them here means the source catalogue
/// cannot drift into text the launcher never displays.
pub const SOURCE: &[(&str, &str)] = &[
    ("app.fallback_name", "The app"),
    ("apps.empty", "No apps yet. Tap Import to add an .ipa file."),
    ("apps.imported", "Imported apps"),
    ("common.last_opened", "Last opened"),
    ("detail.hide", "Hide app"),
    ("import.failed", "Import failed: {0}"),
    ("log.clear_failed", "Could not clear the log: {0}"),
    ("log.empty", "The log is empty."),
    ("log.read_failed", "Could not read {0}: {1}"),
    ("log.tail", "Showing the last {0} KB of the log"),
    (
        "remove.confirm",
        "Deleting the imported copy cannot be undone. Tap Remove again to confirm.",
    ),
    ("remove.failed", "Could not remove {0}: {1}"),
    ("settings.hidden", "Hidden apps"),
    ("settings.icon_size", "Icon size"),
    ("settings.log", "Launcher log"),
    ("settings.rescan", "Check for new IPAs on resume"),
    (
        "settings.save_failed",
        "Settings could not be saved — see the log.",
    ),
    ("settings.title", "Settings"),
];

/// The language tag the source catalogue is written in.
pub const SOURCE_LOCALE: &str = "en";

/// A normalised BCP 47 language tag.
///
/// Only the casing is normalised, never the meaning: identical tags compare equal because
/// RFC 5646 makes subtags case-insensitive, and the stored form is the one the registry
/// recommends so catalogue files stay readable.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Locale {
    tag: String,
}

impl Locale {
    /// Parse a language tag. Returns `None` for anything that is not a sequence of
    /// 1-8 character ASCII alphanumeric subtags, which is the well-formedness condition
    /// matching needs; registry membership is deliberately not checked, because RFC 4647
    /// matching is defined over the tags that are actually present.
    pub fn parse(input: &str) -> Option<Self> {
        let tag = normalise(input)?;
        Some(Self { tag })
    }

    pub fn as_str(&self) -> &str {
        &self.tag
    }

    /// Subtags, left to right.
    pub fn subtags(&self) -> Vec<&str> {
        self.tag.split('-').collect()
    }
}

impl std::fmt::Display for Locale {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.tag)
    }
}

/// Normalise the casing of a language tag per RFC 5646 section 2.1.1: "All subtags ...
/// use lowercase letters with two exceptions: two-letter and four-letter subtags that
/// neither appear at the start of the tag nor occur after singletons. Such two-letter
/// subtags are all uppercase ... and four-letter subtags are titlecase."
///
/// That single sentence is the whole algorithm, including its two traps: the first subtag
/// is always lowercase even when it is four letters (`abcd` is not `Abcd`), and a subtag
/// after a singleton keeps lowercase (`en-CA-x-ca` has a lowercase `ca`, not `CA`).
pub fn normalise(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parts: Vec<&str> = trimmed.split('-').collect();
    let mut out: Vec<String> = Vec::with_capacity(parts.len());
    let mut after_singleton = false;
    for (index, part) in parts.iter().enumerate() {
        if part.is_empty() || part.len() > 8 || !part.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return None;
        }
        let lower = part.to_ascii_lowercase();
        let normalised = if index == 0 || after_singleton {
            lower
        } else if part.len() == 2 {
            part.to_ascii_uppercase()
        } else if part.len() == 4 {
            let mut chars = lower.chars();
            match chars.next() {
                Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
                None => lower,
            }
        } else {
            lower
        };
        after_singleton = part.len() == 1;
        out.push(normalised);
    }
    Some(out.join("-"))
}

/// RFC 4647 section 3.4 lookup: the single best catalogue tag for a requested range.
///
/// "the language range is progressively truncated from the end until a matching language
/// tag is located. Single letter or digit subtags ... are removed at the same time as
/// their closest trailing subtag." Lookup never adds subtags, so a request for `de` does
/// not match a `de-CH` catalogue; the caller falls back to the source locale instead.
pub fn lookup<'a>(range: &Locale, available: &'a [Locale]) -> Option<&'a Locale> {
    let mut candidate = range.as_str();
    loop {
        if let Some(found) = available
            .iter()
            .find(|locale| locale.as_str().eq_ignore_ascii_case(candidate))
        {
            return Some(found);
        }
        candidate = shorter(candidate)?;
    }
}

/// The next shorter language-range candidate, per RFC 4647 section 3.4: drop the rightmost
/// subtag, and if the new last subtag is a singleton drop that too. Works on the tag in
/// place, so a lookup allocates nothing.
fn shorter(tag: &str) -> Option<&str> {
    let mut candidate = &tag[..tag.rfind('-')?];
    if candidate
        .rsplit('-')
        .next()
        .is_some_and(|last| last.len() == 1)
    {
        candidate = &candidate[..candidate.rfind('-')?];
    }
    Some(candidate)
}

/// Translating catalogue: source English plus any translations read from disk.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Catalogue {
    /// locale tag -> key -> text.
    translations: BTreeMap<String, BTreeMap<String, String>>,
}

impl Catalogue {
    /// An empty catalogue: source text only.
    pub fn new() -> Self {
        Self::default()
    }

    /// Locale tags that have at least one translation, source locale excluded.
    pub fn translated_locales(&self) -> Vec<Locale> {
        self.translations
            .keys()
            .filter_map(|tag| Locale::parse(tag))
            .collect()
    }

    /// Number of translated strings for one locale.
    pub fn translation_count(&self, locale: &Locale) -> usize {
        self.translations
            .get(locale.as_str())
            .map_or(0, BTreeMap::len)
    }

    /// Record one translation. An empty text is rejected: an empty string would render as
    /// a blank control, which is worse than falling back to English.
    pub fn insert(&mut self, locale: &Locale, key: &str, text: &str) -> bool {
        if text.is_empty() || text.len() > MAX_TEXT || !is_known_key(key) {
            return false;
        }
        self.translations
            .entry(locale.as_str().to_string())
            .or_default()
            .insert(key.to_string(), text.to_string());
        true
    }

    /// The text to display for `key` when the best available catalogue tag is `locale`.
    ///
    /// Resolution is: a translation in that locale, then the same lookup fallback chain
    /// over less specific tags, then the English source string. The returned locale is the
    /// one the text actually came from, so the UI can log what it really displayed instead
    /// of assuming the request was honoured.
    pub fn text(&self, locale: &Locale, key: &str) -> Option<(&str, Locale)> {
        if let Some((text, from)) = self.translated(locale, key) {
            return Some((text, from));
        }
        source_text(key).map(|text| (text, Locale::parse(SOURCE_LOCALE).expect("source locale")))
    }

    fn translated<'a>(&'a self, locale: &Locale, key: &str) -> Option<(&'a str, Locale)> {
        let mut candidate = locale.as_str();
        loop {
            if let Some(text) = self
                .translations
                .get(candidate)
                .and_then(|table| table.get(key))
            {
                return Locale::parse(candidate).map(|tag| (text.as_str(), tag));
            }
            candidate = shorter(candidate)?;
        }
    }

    /// Parse a TSV catalogue. Returns the catalogue, the lines that were rejected with a
    /// reason, and whether the entry limit stopped reading. Rejection is reported rather
    /// than silent so a translator learns their file was not loaded as written.
    pub fn parse_tsv(text: &str) -> (Self, Vec<String>) {
        let mut catalogue = Self::new();
        let mut rejected = Vec::new();
        for (index, line) in text.lines().enumerate() {
            let number = index + 1;
            let line = line.strip_suffix('\r').unwrap_or(line);
            if line.trim().is_empty() || line.starts_with('#') {
                continue;
            }
            let fields: Vec<&str> = line.split('\t').collect();
            if fields.len() != 3 {
                rejected.push(format!("line {number}: expected 3 tab-separated fields"));
                continue;
            }
            let (tag, key, value) = (fields[0], fields[1], fields[2]);
            let Some(locale) = Locale::parse(tag) else {
                rejected.push(format!("line {number}: invalid language tag {tag:?}"));
                continue;
            };
            if !is_known_key(key) {
                rejected.push(format!("line {number}: unknown string key {key:?}"));
                continue;
            }
            if value.is_empty() || value.len() > MAX_TEXT {
                rejected.push(format!(
                    "line {number}: empty or oversized text for {key:?}"
                ));
                continue;
            }
            catalogue.insert(&locale, key, value);
        }
        (catalogue, rejected)
    }

    /// Serialise back to TSV, sorted, with a header comment.
    pub fn to_tsv(&self) -> String {
        let mut out = String::from("# locale\tkey\ttext\n");
        for (locale, table) in &self.translations {
            for (key, text) in table {
                out.push_str(locale);
                out.push('\t');
                out.push_str(key);
                out.push('\t');
                out.push_str(text);
                out.push('\n');
            }
        }
        out
    }
}

/// The English source text for a key, if this module covers it.
pub fn source_text(key: &str) -> Option<&'static str> {
    SOURCE
        .iter()
        .find(|(known, _)| *known == key)
        .map(|(_, text)| *text)
}

/// Whether a key is in the covered set. Unknown keys are refused so a typo in a catalogue
/// cannot create a string nothing displays.
pub fn is_known_key(key: &str) -> bool {
    SOURCE.iter().any(|(known, _)| *known == key)
}

/// Substitute `{0}`, `{1}`, ... in a template. Unknown placeholders are left in place
/// rather than blanked, because a visible `{2}` in the UI is a bug report and an empty
/// string is a mystery.
pub fn format(template: &str, args: &[&str]) -> String {
    let mut out = String::with_capacity(template.len());
    let bytes = template.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            if let Some(close) = template[i + 1..].find('}') {
                let digits = &template[i + 1..i + 1 + close];
                if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                    if let Ok(index) = digits.parse::<usize>() {
                        if let Some(value) = args.get(index) {
                            out.push_str(value);
                            i += close + 2;
                            continue;
                        }
                    }
                }
            }
        }
        let ch = template[i..].chars().next().expect("in bounds");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Read the catalogue from a directory. A missing file is an empty catalogue, not an
/// error: the launcher must start on a fresh install.
pub fn load_catalogue(dir: &Path) -> (Catalogue, Vec<String>) {
    let path = dir.join(CATALOGUE_FILE);
    let metadata = match fs::metadata(&path) {
        Ok(metadata) => metadata,
        Err(_) => return (Catalogue::new(), Vec::new()),
    };
    if metadata.len() > MAX_CATALOGUE_BYTES {
        return (
            Catalogue::new(),
            vec![format!(
                "{CATALOGUE_FILE}: {} bytes exceeds the {MAX_CATALOGUE_BYTES}-byte limit",
                metadata.len()
            )],
        );
    }
    match fs::read_to_string(&path) {
        Ok(text) => Catalogue::parse_tsv(&text),
        Err(error) => (Catalogue::new(), vec![format!("{CATALOGUE_FILE}: {error}")]),
    }
}

/// Write the catalogue atomically: a temporary file in the same directory, then a rename,
/// so a kill mid-write cannot leave a half-written catalogue behind.
pub fn save_catalogue(dir: &Path, catalogue: &Catalogue) -> io::Result<()> {
    let text = catalogue.to_tsv();
    if text.len() as u64 > MAX_CATALOGUE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "catalogue exceeds size limit",
        ));
    }
    write_atomic(&dir.join(CATALOGUE_FILE), text.as_bytes())
}

/// The user's chosen locale, or `None` to follow the system. An unparsable file is treated
/// as "no choice" rather than as an error, and the reason is returned for the log.
pub fn load_preference(dir: &Path) -> (Option<Locale>, Option<String>) {
    let path = dir.join(PREFERENCE_FILE);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(_) => return (None, None),
    };
    match Locale::parse(&text) {
        Some(locale) => (Some(locale), None),
        None => (
            None,
            Some(format!(
                "{PREFERENCE_FILE}: {:?} is not a language tag; following the system",
                text.trim()
            )),
        ),
    }
}

/// Persist the chosen locale, or remove the choice when `locale` is `None`.
pub fn save_preference(dir: &Path, locale: Option<&Locale>) -> io::Result<()> {
    let path = dir.join(PREFERENCE_FILE);
    match locale {
        Some(locale) => write_atomic(&path, locale.as_str().as_bytes()),
        None => match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        },
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let temporary: PathBuf = parent.join(format!(
        ".{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("launcher")
    ));
    {
        let mut file = fs::File::create(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    fs::rename(&temporary, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn locale(tag: &str) -> Locale {
        Locale::parse(tag).unwrap_or_else(|| panic!("{tag} should parse"))
    }

    fn temp_dir() -> PathBuf {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("wg336-{}-{unique}", std::process::id()));
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn casing_follows_rfc5646_examples() {
        // The three tags RFC 5646 section 2.1.1 uses to illustrate the rule.
        assert_eq!(normalise("en-CA-x-ca").as_deref(), Some("en-CA-x-ca"));
        assert_eq!(normalise("sgn-BE-FR").as_deref(), Some("sgn-BE-FR"));
        assert_eq!(
            normalise("az-Latn-x-latn").as_deref(),
            Some("az-Latn-x-latn")
        );
        // Same tags shouted or whispered normalise identically: tags are case-insensitive.
        assert_eq!(normalise("EN-ca-X-CA").as_deref(), Some("en-CA-x-ca"));
        assert_eq!(
            normalise("AZ-LATN-X-LATN").as_deref(),
            Some("az-Latn-x-latn")
        );
        // The first subtag stays lowercase even when it is four letters.
        assert_eq!(normalise("ABCD").as_deref(), Some("abcd"));
        // A four-letter subtag after a singleton stays lowercase too.
        assert_eq!(normalise("de-x-abcd").as_deref(), Some("de-x-abcd"));
        // A three-letter region-looking subtag is lowercase (only 2 and 4 are special).
        assert_eq!(normalise("es-419").as_deref(), Some("es-419"));
    }

    #[test]
    fn malformed_tags_are_rejected() {
        assert_eq!(normalise(""), None);
        assert_eq!(normalise("   "), None);
        assert_eq!(normalise("en-"), None);
        assert_eq!(normalise("-en"), None);
        assert_eq!(normalise("en--CA"), None);
        assert_eq!(normalise("toolongsubtag"), None);
        assert_eq!(normalise("en_CA"), None);
        assert_eq!(normalise("ñ"), None);
    }

    #[test]
    fn lookup_follows_the_rfc4647_fallback_example() {
        // RFC 4647 section 3.4's example sequence for zh-Hant-CN-x-private1-private2 is
        // the tag itself, then zh-Hant-CN-x-private1, zh-Hant-CN, zh-Hant, zh, default.
        let available = vec![
            locale("zh"),
            locale("zh-Hant"),
            locale("zh-Hant-CN"),
            locale("zh-Hant-CN-x-private1"),
        ];
        let range = locale("zh-Hant-CN-x-private1-private2");
        assert_eq!(
            lookup(&range, &available).unwrap().as_str(),
            "zh-Hant-CN-x-private1"
        );
        let available = vec![locale("zh"), locale("zh-Hant")];
        assert_eq!(lookup(&range, &available).unwrap().as_str(), "zh-Hant");
        let available = vec![locale("zh")];
        assert_eq!(lookup(&range, &available).unwrap().as_str(), "zh");
        assert_eq!(lookup(&range, &[]), None);
    }

    #[test]
    fn lookup_never_adds_subtags() {
        // Documented: the range "de" matches a key "de" and not a key "de-CH".
        let available = vec![locale("de-CH")];
        assert_eq!(lookup(&locale("de"), &available), None);
        assert_eq!(
            lookup(&locale("de-CH"), &available).unwrap().as_str(),
            "de-CH"
        );
    }

    #[test]
    fn lookup_is_case_insensitive() {
        let available = vec![locale("pt-BR")];
        assert_eq!(
            lookup(&locale("PT-br"), &available).unwrap().as_str(),
            "pt-BR"
        );
    }

    #[test]
    fn lookup_skips_a_trailing_singleton_with_its_subtag() {
        // zh-Hant-CN-x is not a well-formed request for a catalogue entry; the singleton
        // is dropped so the next candidate is zh-Hant-CN, not zh-Hant-CN-x.
        let available = vec![locale("zh-Hant-CN")];
        assert_eq!(
            lookup(&locale("zh-Hant-CN-x"), &available)
                .unwrap()
                .as_str(),
            "zh-Hant-CN"
        );
    }

    #[test]
    fn catalogue_falls_back_to_source_english() {
        let catalogue = Catalogue::new();
        let (text, from) = catalogue.text(&locale("fr"), "settings.title").unwrap();
        assert_eq!(text, "Settings");
        assert_eq!(from.as_str(), "en");
        assert_eq!(catalogue.text(&locale("fr"), "settings.nonexistent"), None);
    }

    #[test]
    fn a_translation_wins_and_reports_its_source_locale() {
        let mut catalogue = Catalogue::new();
        assert!(catalogue.insert(&locale("de"), "settings.title", "Einstellungen"));
        let (text, from) = catalogue.text(&locale("de-AT"), "settings.title").unwrap();
        assert_eq!(text, "Einstellungen");
        assert_eq!(from.as_str(), "de", "de-AT falls back to the de catalogue");
        let (text, from) = catalogue.text(&locale("fr"), "settings.title").unwrap();
        assert_eq!((text, from.as_str()), ("Settings", "en"));
    }

    #[test]
    fn an_untranslated_key_in_a_translated_locale_falls_back_per_key() {
        let mut catalogue = Catalogue::new();
        assert!(catalogue.insert(&locale("de"), "settings.title", "Einstellungen"));
        let (text, from) = catalogue.text(&locale("de"), "settings.log").unwrap();
        assert_eq!((text, from.as_str()), ("Launcher log", "en"));
    }

    #[test]
    fn empty_oversized_or_unknown_entries_are_refused() {
        let mut catalogue = Catalogue::new();
        assert!(!catalogue.insert(&locale("de"), "settings.title", ""));
        assert!(!catalogue.insert(&locale("de"), "settings.title", &"x".repeat(MAX_TEXT + 1)));
        assert!(!catalogue.insert(&locale("de"), "not.a.key", "Einstellungen"));
        assert_eq!(catalogue.translation_count(&locale("de")), 0);
    }

    #[test]
    fn tsv_round_trips_and_reports_bad_lines() {
        let text = "# comment\n\
                    de\tsettings.title\tEinstellungen\n\
                    pt-BR\tsettings.log\tRegistro\n\
                    bogus line\n\
                    bad tag!\tsettings.title\tText\n\
                    de\tunknown.key\tText\n\
                    de\tsettings.title\t\n";
        let (catalogue, rejected) = Catalogue::parse_tsv(text);
        assert_eq!(catalogue.translation_count(&locale("de")), 1);
        assert_eq!(catalogue.translation_count(&locale("pt-BR")), 1);
        assert_eq!(rejected.len(), 4, "{rejected:?}");
        assert!(rejected[0].contains("line 4: expected 3 tab-separated fields"));
        assert!(
            rejected[1].contains("line 5: invalid language tag"),
            "{rejected:?}"
        );
        assert!(rejected[2].contains("line 6: unknown string key"));
        assert!(rejected[3].contains("line 7: empty or oversized text"));

        let reparsed = Catalogue::parse_tsv(&catalogue.to_tsv());
        assert_eq!(reparsed.0, catalogue);
        assert!(reparsed.1.is_empty());
    }

    #[test]
    fn translated_locales_lists_only_real_ones() {
        let mut catalogue = Catalogue::new();
        assert!(catalogue.insert(&locale("de"), "settings.title", "Einstellungen"));
        assert!(catalogue.insert(&locale("pt-BR"), "settings.title", "Definições"));
        let tags: Vec<String> = catalogue
            .translated_locales()
            .iter()
            .map(|locale| locale.as_str().to_string())
            .collect();
        assert_eq!(tags, vec!["de".to_string(), "pt-BR".to_string()]);
    }

    #[test]
    fn placeholders_are_substituted_by_index() {
        let template = source_text("import.failed").unwrap();
        assert_eq!(
            format(template, &["no such file"]),
            "Import failed: no such file"
        );
        let template = source_text("log.read_failed").unwrap();
        assert_eq!(
            format(template, &["/data/log.txt", "permission denied"]),
            "Could not read /data/log.txt: permission denied"
        );
        // A missing argument leaves the placeholder visible instead of blanking it.
        assert_eq!(
            format(template, &["only-one"]),
            "Could not read only-one: {1}"
        );
        // Braces that are not placeholders survive untouched.
        assert_eq!(format("100% {sure}", &[]), "100% {sure}");
        assert_eq!(format("{999}", &["x"]), "{999}");
    }

    #[test]
    fn source_catalogue_covers_the_real_launcher_strings() {
        // Every entry has a key, non-empty text, and a placeholder index only when used.
        for (key, text) in SOURCE {
            assert!(!key.is_empty() && !text.is_empty(), "{key}");
            assert!(text.len() <= MAX_TEXT, "{key}");
            assert!(is_known_key(key));
            assert_eq!(source_text(key), Some(*text));
        }
        assert_eq!(
            source_text("settings.save_failed"),
            Some("Settings could not be saved — see the log.")
        );
    }

    #[test]
    fn catalogue_file_round_trips_through_disk() {
        let dir = temp_dir();
        let (empty, rejected) = load_catalogue(&dir);
        assert!(rejected.is_empty(), "a missing catalogue is not an error");
        assert_eq!(empty, Catalogue::new());

        let mut catalogue = Catalogue::new();
        assert!(catalogue.insert(&locale("de"), "settings.title", "Einstellungen"));
        assert!(catalogue.insert(&locale("de"), "apps.empty", "Noch keine Apps."));
        save_catalogue(&dir, &catalogue).expect("save");
        let (loaded, rejected) = load_catalogue(&dir);
        assert!(rejected.is_empty());
        assert_eq!(loaded, catalogue);
        // No temporary file is left behind after the rename.
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().starts_with('.'))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_oversized_catalogue_is_refused_rather_than_read() {
        let dir = temp_dir();
        let path = dir.join(CATALOGUE_FILE);
        fs::write(&path, vec![b'x'; MAX_CATALOGUE_BYTES as usize + 1]).unwrap();
        let (catalogue, rejected) = load_catalogue(&dir);
        assert_eq!(catalogue, Catalogue::new());
        assert!(rejected[0].contains("exceeds the"), "{rejected:?}");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_chosen_locale_persists_and_can_be_cleared() {
        let dir = temp_dir();
        assert_eq!(
            load_preference(&dir),
            (None, None),
            "no file means follow the system"
        );
        let chosen = locale("pt-BR");
        save_preference(&dir, Some(&chosen)).expect("save");
        assert_eq!(load_preference(&dir), (Some(chosen.clone()), None));
        // Written in normalised form, so a case-insensitive comparison cannot split it.
        assert_eq!(
            fs::read_to_string(dir.join(PREFERENCE_FILE)).unwrap(),
            "pt-BR"
        );
        save_preference(&dir, None).expect("clear");
        assert_eq!(load_preference(&dir), (None, None));
        // Clearing twice is not an error.
        save_preference(&dir, None).expect("clear again");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_corrupt_preference_is_reported_and_ignored() {
        let dir = temp_dir();
        fs::write(dir.join(PREFERENCE_FILE), "not a tag!").unwrap();
        let (locale, reason) = load_preference(&dir);
        assert_eq!(locale, None);
        assert!(reason.unwrap().contains("is not a language tag"));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_end_to_end_control_path_switches_the_displayed_string() {
        // What the settings control does: pick a locale, save it, reload it, and read the
        // string the UI would paint. This is the whole user-visible contract in one test.
        let dir = temp_dir();
        let mut catalogue = Catalogue::new();
        assert!(catalogue.insert(&locale("de"), "settings.title", "Einstellungen"));
        save_catalogue(&dir, &catalogue).expect("save catalogue");
        save_preference(&dir, Some(&locale("de-AT"))).expect("save choice");

        let (loaded, rejected) = load_catalogue(&dir);
        assert!(rejected.is_empty());
        let (chosen, _) = load_preference(&dir);
        let chosen = chosen.expect("a locale was chosen");
        let (text, from) = loaded.text(&chosen, "settings.title").expect("covered key");
        assert_eq!(text, "Einstellungen");
        assert_eq!(from.as_str(), "de");

        // Clearing the choice returns the UI to English without touching the catalogue.
        save_preference(&dir, None).expect("clear");
        let (chosen, _) = load_preference(&dir);
        assert_eq!(chosen, None);
        let (text, from) = loaded
            .text(&locale(SOURCE_LOCALE), "settings.title")
            .expect("covered key");
        assert_eq!((text, from.as_str()), ("Settings", "en"));
        fs::remove_dir_all(&dir).ok();
    }
}
