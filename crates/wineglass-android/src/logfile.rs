//! Process-wide log sink.
//!
//! The in-app log viewer reads the same file this writes, so the Android
//! launcher never needs a terminal. Every line is also mirrored to stderr,
//! which reaches logcat.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

/// The file is trimmed once it grows past this many bytes.
pub const MAX_BYTES: u64 = 2 * 1024 * 1024;
/// How much of the end is kept when trimming.
pub const KEEP_BYTES: u64 = 512 * 1024;

/// Rewrites `path` to its last `keep` bytes (from a line boundary) when it is
/// longer than `max`. Returns whether it trimmed.
pub fn trim_file(path: &Path, max: u64, keep: u64) -> bool {
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let Ok(len) = f.metadata().map(|m| m.len()) else {
        return false;
    };
    if len <= max || f.seek(SeekFrom::Start(len - keep.min(len))).is_err() {
        return false;
    }
    let mut tail = Vec::new();
    if f.read_to_end(&mut tail).is_err() {
        return false;
    }
    if let Some(i) = tail.iter().position(|b| *b == b'\n') {
        tail.drain(..=i);
    }
    fs::write(path, tail).is_ok()
}

#[derive(Clone)]
pub struct Log {
    path: PathBuf,
    file: Arc<Mutex<Option<File>>>,
    written: Arc<AtomicU64>,
}

impl Log {
    pub fn open(path: PathBuf) -> Self {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        trim_file(&path, MAX_BYTES, KEEP_BYTES);
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .ok();
        Self {
            path,
            file: Arc::new(Mutex::new(file)),
            written: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn line(&self, args: fmt::Arguments<'_>) {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let text = format!("{}.{:03} {args}", stamp.as_secs(), stamp.subsec_millis());
        eprintln!("{text}");
        if let Ok(mut guard) = self.file.lock() {
            if let Some(file) = guard.as_mut() {
                let _ = writeln!(file, "{text}");
                let _ = file.flush();
                // O_APPEND keeps the handle valid after the file is rewritten.
                let total = self.written.fetch_add(text.len() as u64 + 1, Ordering::Relaxed);
                if total > MAX_BYTES / 8 {
                    self.written.store(0, Ordering::Relaxed);
                    trim_file(&self.path, MAX_BYTES, KEEP_BYTES);
                }
            }
        }
    }
}

#[macro_export]
macro_rules! wlog {
    ($log:expr, $($arg:tt)*) => {
        $log.line(format_args!($($arg)*))
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trim_keeps_whole_tail_lines() {
        let dir = std::env::temp_dir().join(format!("wg-logfile-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let p = dir.join("l.log");
        let body: String = (0..1000).map(|i| format!("line {i:04}\n")).collect();
        fs::write(&p, &body).unwrap();
        assert!(!trim_file(&p, 1_000_000, 100));
        assert!(trim_file(&p, 5000, 100));
        let out = fs::read_to_string(&p).unwrap();
        assert!(out.len() <= 100 && out.starts_with("line ") && out.ends_with("0999\n"));
        let _ = fs::remove_dir_all(&dir);
    }
}
