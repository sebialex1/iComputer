//! Persistent error surface for imports that failed.
//!
//! The launcher's import path already shows a one-line notice, but that notice lives in
//! memory: it disappears when the activity is recreated, it keeps no record of what failed,
//! and it cannot tell a first failure from the tenth retry of the same broken file. That
//! makes a failing import indistinguishable from a shrug — the user sees a flash of text,
//! and nothing afterwards says which file was rejected or why.
//!
//! This module is the durable side of that surface. Failures are recorded with their reason
//! and first/last sighting, merged when the same file fails again, written to disk
//! atomically, and only reported as a pending notice until the user acknowledges them. The
//! acknowledgement is itself persisted, so a dismissed error does not reappear after a
//! restart — the failure that keeps a surface honest is the one that survives being ignored.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// How many distinct failures are retained. Beyond this the oldest by last sighting is
/// dropped, so a user repeatedly retrying a broken file cannot grow the record without bound.
pub const MAX_ENTRIES: usize = 50;

/// Longest file name or reason kept verbatim; longer text is elided so one pathological
/// path cannot push the rest of the notice out of view.
pub const MAX_FIELD: usize = 120;

/// On-disk header. Bumped only if the format changes incompatibly.
const HEADER: &str = "wineglass-import-failures\t1";

/// One file that failed to import.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportFailure {
    /// Name of the file the user tried to import.
    pub name: String,
    /// Why it failed, as the loader reported it.
    pub reason: String,
    /// How many times this file has failed with this reason.
    pub count: u32,
    /// Unix seconds of the first failure.
    pub first_seen: u64,
    /// Unix seconds of the most recent failure.
    pub last_seen: u64,
}

impl ImportFailure {
    fn merge(&mut self, now: u64) {
        self.count = self.count.saturating_add(1);
        self.last_seen = now.max(self.first_seen);
    }
}

/// The retained failures plus whether the user still needs to see them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ImportFailureLog {
    entries: Vec<ImportFailure>,
    acknowledged: bool,
}

impl ImportFailureLog {
    /// An empty log with nothing pending.
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            acknowledged: false,
        }
    }

    /// Record a failure, merging it into an existing entry for the same file and reason.
    ///
    /// Merging is what turns "the same broken file failed again" into a count instead of
    /// fifty identical lines, and re-arms the notice: a new failure is news even if the
    /// user dismissed the previous one.
    pub fn record(&mut self, name: &str, reason: &str, now: u64) {
        let name = clip(name);
        let reason = clip(reason);
        if let Some(existing) = self
            .entries
            .iter_mut()
            .find(|e| e.name == name && e.reason == reason)
        {
            existing.merge(now);
        } else {
            self.entries.push(ImportFailure {
                name,
                reason,
                count: 1,
                first_seen: now,
                last_seen: now,
            });
            self.trim();
        }
        self.acknowledged = false;
    }

    /// Retained failures, oldest first sighting first.
    pub fn entries(&self) -> &[ImportFailure] {
        &self.entries
    }

    /// Whether the user has already dismissed every recorded failure.
    pub fn is_acknowledged(&self) -> bool {
        self.acknowledged
    }

    /// The notice the launcher should show, or `None` when there is nothing new to say.
    ///
    /// Silence when the log is empty or already acknowledged is the point: an error surface
    /// that keeps reappearing after being dismissed trains the user to ignore it.
    pub fn notice(&self) -> Option<String> {
        if self.entries.is_empty() || self.acknowledged {
            return None;
        }
        let newest = self
            .entries
            .iter()
            .max_by_key(|e| e.last_seen)
            .expect("non-empty");
        let repeats = if newest.count > 1 {
            format!(" ({} times)", newest.count)
        } else {
            String::new()
        };
        let rest = self.entries.len() - 1;
        if rest == 0 {
            Some(format!(
                "Import failed: {} — {}{repeats}",
                newest.name, newest.reason
            ))
        } else {
            Some(format!(
                "Import failed: {} — {}{repeats}, and {rest} other file{}",
                newest.name,
                newest.reason,
                if rest == 1 { "" } else { "s" }
            ))
        }
    }

    /// Dismiss the notice. Persisted by the caller's next [`save`](Self::save).
    pub fn acknowledge(&mut self) {
        if !self.entries.is_empty() {
            self.acknowledged = true;
        }
    }

    /// Drop every recorded failure, for a "clear" control.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.acknowledged = false;
    }

    /// Diagnostic line for the launcher log.
    pub fn log_line(&self) -> String {
        format!(
            "[import-failures] {} recorded, pending={}, repeats={}",
            self.entries.len(),
            self.notice().is_some(),
            self.entries.iter().map(|e| e.count.saturating_sub(1)).sum::<u32>()
        )
    }

    /// Keep the newest [`MAX_ENTRIES`] by last sighting.
    fn trim(&mut self) {
        if self.entries.len() <= MAX_ENTRIES {
            return;
        }
        self.entries.sort_by_key(|e| e.last_seen);
        let excess = self.entries.len() - MAX_ENTRIES;
        self.entries.drain(..excess);
    }

    /// Write the log to `path`, replacing it atomically.
    ///
    /// The temporary file is written alongside the target and renamed, so a crash mid-write
    /// leaves the previous record intact rather than a truncated file that would parse as
    /// "nothing ever failed".
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut text = String::with_capacity(64 + self.entries.len() * 48);
        text.push_str(HEADER);
        text.push('\t');
        text.push(if self.acknowledged { '1' } else { '0' });
        text.push('\n');
        for entry in self.entries.iter() {
            text.push_str(&field(&entry.name));
            text.push('\t');
            text.push_str(&field(&entry.reason));
            text.push('\t');
            text.push_str(&entry.count.to_string());
            text.push('\t');
            text.push_str(&entry.first_seen.to_string());
            text.push('\t');
            text.push_str(&entry.last_seen.to_string());
            text.push('\n');
        }
        let temp = temp_path(path);
        fs::write(&temp, text.as_bytes())?;
        fs::rename(&temp, path)
    }

    /// Read the log at `path`.
    ///
    /// A missing file is an empty log, not an error: the first run has no history. A file
    /// written by a newer format, or with unreadable lines, degrades to whatever could be
    /// understood rather than failing the launcher's startup.
    pub fn load(path: &Path) -> io::Result<Self> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::new()),
            Err(error) => return Err(error),
        };
        let mut lines = text.lines();
        let header = lines.next().unwrap_or_default();
        let mut fields = header.split('\t');
        if fields.next() != Some("wineglass-import-failures") || fields.next() != Some("1") {
            return Ok(Self::new());
        }
        let acknowledged = fields.next() == Some("1");
        let mut log = Self {
            entries: Vec::new(),
            acknowledged,
        };
        for line in lines {
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() != 5 {
                continue;
            }
            let (Ok(count), Ok(first_seen), Ok(last_seen)) = (
                parts[2].parse::<u32>(),
                parts[3].parse::<u64>(),
                parts[4].parse::<u64>(),
            ) else {
                continue;
            };
            if parts[0].is_empty() || count == 0 {
                continue;
            }
            log.entries.push(ImportFailure {
                name: parts[0].to_string(),
                reason: parts[1].to_string(),
                count,
                first_seen,
                last_seen,
            });
        }
        log.trim();
        Ok(log)
    }
}

/// Trim a field to [`MAX_FIELD`] characters, counting characters so a multi-byte name is
/// never cut mid-codepoint.
fn clip(text: &str) -> String {
    let text = text.trim();
    if text.chars().count() <= MAX_FIELD {
        return text.to_string();
    }
    let mut out: String = text.chars().take(MAX_FIELD - 1).collect();
    out.push('…');
    out
}

/// Serialise one field: tabs and newlines would corrupt the record layout, so they become
/// spaces. File names cannot contain a slash, but they can contain almost anything else.
fn field(text: &str) -> String {
    text.chars()
        .map(|c| if c == '\t' || c == '\n' || c == '\r' { ' ' } else { c })
        .collect()
}

fn temp_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(".tmp");
    path.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "wineglass-import-failures-{tag}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn a_failure_becomes_a_notice_naming_the_file_and_reason() {
        let mut log = ImportFailureLog::new();
        assert_eq!(log.notice(), None, "an empty log says nothing");
        log.record("Notes.ipa", "unsupported compression method", 100);
        assert_eq!(
            log.notice().as_deref(),
            Some("Import failed: Notes.ipa — unsupported compression method")
        );
    }

    #[test]
    fn the_same_file_failing_again_is_merged_not_repeated() {
        let mut log = ImportFailureLog::new();
        log.record("Notes.ipa", "truncated", 100);
        log.record("Notes.ipa", "truncated", 200);
        assert_eq!(log.entries().len(), 1);
        let entry = &log.entries()[0];
        assert_eq!(entry.count, 2);
        assert_eq!(entry.first_seen, 100, "first sighting is preserved");
        assert_eq!(entry.last_seen, 200, "last sighting advances");
        assert!(
            log.notice().as_deref().unwrap().ends_with("(2 times)"),
            "{:?}",
            log.notice()
        );
        // A different reason is a different failure, not a repeat.
        log.record("Notes.ipa", "permission denied", 300);
        assert_eq!(log.entries().len(), 2);
    }

    #[test]
    fn the_notice_reports_the_most_recent_failure_and_counts_the_rest() {
        let mut log = ImportFailureLog::new();
        log.record("A.ipa", "bad", 100);
        log.record("B.ipa", "worse", 300);
        let notice = log.notice().unwrap();
        assert!(notice.contains("B.ipa"), "{notice}");
        assert!(notice.ends_with("and 1 other file"), "{notice}");
        log.record("C.ipa", "worst", 400);
        assert!(log.notice().unwrap().ends_with("and 2 other files"));
    }

    #[test]
    fn dismissal_persists_so_the_notice_does_not_come_back() {
        let dir = scratch("dismiss");
        let path = dir.join("failures");
        let mut log = ImportFailureLog::new();
        log.record("Notes.ipa", "truncated", 100);
        assert!(log.notice().is_some());
        log.acknowledge();
        assert_eq!(log.notice(), None, "a dismissed notice stays dismissed");
        log.save(&path).unwrap();

        // Restart: the record survives, and so does the dismissal.
        let reloaded = ImportFailureLog::load(&path).unwrap();
        assert_eq!(reloaded.entries().len(), 1, "the record is still there");
        assert!(reloaded.is_acknowledged());
        assert_eq!(reloaded.notice(), None, "no notice after a restart");
        // A new failure re-arms it, because it is news.
        let mut log = reloaded;
        log.record("Other.ipa", "empty archive", 500);
        assert!(log.notice().is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_record_survives_a_round_trip_unchanged() {
        let dir = scratch("roundtrip");
        let path = dir.join("nested").join("failures");
        let mut log = ImportFailureLog::new();
        log.record("Notes.ipa", "truncated", 100);
        log.record("Notes.ipa", "truncated", 150);
        log.record("Ünïcødé App.ipa", "signature invalid", 200);
        log.save(&path).unwrap();
        let reloaded = ImportFailureLog::load(&path).unwrap();
        assert_eq!(reloaded.entries(), log.entries());
        assert_eq!(reloaded, log);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_file_is_an_empty_log_and_junk_degrades_quietly() {
        let dir = scratch("junk");
        let path = dir.join("failures");
        let empty = ImportFailureLog::load(&path).unwrap();
        assert_eq!(empty, ImportFailureLog::new());

        fs::create_dir_all(&dir).unwrap();
        fs::write(&path, "not our file at all\nwhatever\n").unwrap();
        assert_eq!(ImportFailureLog::load(&path).unwrap(), ImportFailureLog::new());

        // A valid header with one good line and two broken ones keeps the good line.
        fs::write(
            &path,
            "wineglass-import-failures\t1\t0\nNotes.ipa\ttruncated\t3\t10\t20\nbroken\n\n",
        )
        .unwrap();
        let log = ImportFailureLog::load(&path).unwrap();
        assert_eq!(log.entries().len(), 1);
        assert_eq!(log.entries()[0].count, 3);
        assert!(!log.is_acknowledged());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tabs_and_newlines_in_a_reason_cannot_corrupt_the_record() {
        let dir = scratch("hostile");
        let path = dir.join("failures");
        let mut log = ImportFailureLog::new();
        log.record("Notes.ipa", "line one\n\tline two", 100);
        log.save(&path).unwrap();
        let reloaded = ImportFailureLog::load(&path).unwrap();
        assert_eq!(reloaded.entries().len(), 1);
        assert_eq!(reloaded.entries()[0].reason, "line one  line two");
        assert_eq!(reloaded.entries()[0].name, "Notes.ipa");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_record_does_not_grow_without_bound() {
        let mut log = ImportFailureLog::new();
        for i in 0..(MAX_ENTRIES + 20) {
            log.record(&format!("File{i}.ipa"), "bad", i as u64);
        }
        assert_eq!(log.entries().len(), MAX_ENTRIES);
        // The oldest sightings are the ones dropped.
        assert_eq!(log.entries()[0].name, format!("File{}.ipa", 20));
        assert_eq!(
            log.entries().last().unwrap().name,
            format!("File{}.ipa", MAX_ENTRIES + 19)
        );
    }

    #[test]
    fn long_fields_are_clipped_at_a_character_boundary() {
        let long = "é".repeat(MAX_FIELD + 10);
        let mut log = ImportFailureLog::new();
        log.record(&long, "bad", 100);
        let name = &log.entries()[0].name;
        assert_eq!(name.chars().count(), MAX_FIELD);
        assert!(name.ends_with('…'));
        // Survives the round trip rather than growing again.
        assert_eq!(clip(name), *name);
    }

    #[test]
    fn clearing_removes_the_record_and_the_notice() {
        let dir = scratch("clear");
        let path = dir.join("failures");
        let mut log = ImportFailureLog::new();
        log.record("Notes.ipa", "bad", 100);
        log.acknowledge();
        log.clear();
        assert!(log.entries().is_empty());
        assert_eq!(log.notice(), None);
        assert!(!log.is_acknowledged());
        log.save(&path).unwrap();
        assert_eq!(ImportFailureLog::load(&path).unwrap(), ImportFailureLog::new());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn log_line_summarises_state() {
        let mut log = ImportFailureLog::new();
        log.record("A.ipa", "bad", 1);
        log.record("A.ipa", "bad", 2);
        assert_eq!(
            log.log_line(),
            "[import-failures] 1 recorded, pending=true, repeats=1"
        );
        log.acknowledge();
        assert_eq!(
            log.log_line(),
            "[import-failures] 1 recorded, pending=false, repeats=1"
        );
    }
}
