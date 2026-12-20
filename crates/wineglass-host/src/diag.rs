//! Crash diagnostics helpers shared by the desktop and Android hosts.
//!
//! Everything here is pure or touches only the paths it is given, so it is
//! testable on the desktop. Nothing in this module may log URLs, filesystem
//! paths, headers or bodies: all free text goes through [`redact`].

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

// ------------------------------------------------------ guest context

static GUEST_PC: AtomicU64 = AtomicU64::new(0);
static GUEST_LR: AtomicU64 = AtomicU64::new(0);
static GUEST_SLIDE: AtomicU64 = AtomicU64::new(0);

/// Records where the guest interpreter last was. Cheap (relaxed stores), so
/// the runtime may call it at call boundaries; the panic hook reads it.
pub fn set_guest_context(pc: u64, lr: u64) {
    GUEST_PC.store(pc, Ordering::Relaxed);
    GUEST_LR.store(lr, Ordering::Relaxed);
}

/// Records the main image slide once it is known.
pub fn set_guest_slide(slide: u64) {
    GUEST_SLIDE.store(slide, Ordering::Relaxed);
}

/// Returns `(pc, lr, slide)`; all zero when no guest is running.
pub fn guest_context() -> (u64, u64, u64) {
    (
        GUEST_PC.load(Ordering::Relaxed),
        GUEST_LR.load(Ordering::Relaxed),
        GUEST_SLIDE.load(Ordering::Relaxed),
    )
}

// ---------------------------------------------------------- redaction

const MAX_TEXT: usize = 400;

/// Removes anything that looks like a URL or filesystem path and bounds the
/// length. Header-like `Name: value` text for common secret-bearing headers
/// is dropped too.
pub fn redact(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    for header in ["authorization:", "cookie:", "set-cookie:", "x-api-key:"] {
        if let Some(at) = lower.find(header) {
            let mut head = text[..at].to_string();
            head.push_str("<header redacted>");
            return truncate(&head);
        }
    }
    let mut out = String::new();
    for (i, word) in text.split(' ').enumerate() {
        if i > 0 {
            out.push(' ');
        }
        let core = word.trim_matches(|c: char| "\"'()<>[],;".contains(c));
        if core.contains("://") {
            out.push_str("<url>");
        } else if core.starts_with('/') && core[1..].contains('/') {
            out.push_str("<path>");
        } else {
            out.push_str(word);
        }
    }
    truncate(&out.replace(['\n', '\r'], " "))
}

fn truncate(text: &str) -> String {
    if text.len() <= MAX_TEXT {
        return text.to_string();
    }
    let mut end = MAX_TEXT;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &text[..end])
}

// -------------------------------------------------------- rate limiter

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Verdict {
    Emit,
    /// Emit this line and append a "further lines suppressed" notice.
    EmitFinal,
    Suppress,
}

/// Per-key line caps for noisy traces (worker calls, first-call imports).
#[derive(Default)]
pub struct RateLimiter {
    counts: Mutex<HashMap<String, u32>>,
}

impl RateLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Counts one line for `key`; the first `cap` lines are emitted.
    pub fn check(&self, key: &str, cap: u32) -> Verdict {
        let Ok(mut map) = self.counts.lock() else {
            return Verdict::Emit;
        };
        let n = map.entry(key.to_string()).or_insert(0);
        *n = n.saturating_add(1);
        if *n < cap {
            Verdict::Emit
        } else if *n == cap {
            Verdict::EmitFinal
        } else {
            Verdict::Suppress
        }
    }

    /// Number of lines dropped for `key`, for a closing summary.
    pub fn suppressed(&self, key: &str, cap: u32) -> u32 {
        self.counts
            .lock()
            .ok()
            .and_then(|m| m.get(key).copied())
            .map_or(0, |n| n.saturating_sub(cap))
    }
}

// ------------------------------------------------------------ symbols

/// Nearest symbol at or below `addr`. `symbols` must be sorted by address.
/// Returns the name and the offset; `None` when more than `max_gap` away.
pub fn nearest_symbol<'a>(
    symbols: &'a [(u64, String)],
    addr: u64,
    max_gap: u64,
) -> Option<(&'a str, u64)> {
    let idx = symbols.partition_point(|(a, _)| *a <= addr);
    let (base, name) = symbols.get(idx.checked_sub(1)?)?;
    let off = addr - base;
    (off <= max_gap).then_some((name.as_str(), off))
}

pub struct FaultReport {
    pub kind: &'static str,
    pub fault_addr: u64,
    pub pc: u64,
    pub lr: u64,
    pub sp: u64,
    /// x0..x30
    pub regs: [u64; 31],
    pub slide: u64,
}

/// Formats a guest fault as log lines. `symbolize` maps an unslid address
/// to `(symbol, offset)`.
pub fn format_fault(
    r: &FaultReport,
    symbolize: &dyn Fn(u64) -> Option<(String, u64)>,
) -> Vec<String> {
    let sym = |addr: u64| -> String {
        match symbolize(addr.wrapping_sub(r.slide)) {
            Some((name, off)) => format!("{addr:#x} ({}+{off:#x})", redact(&name)),
            None => format!("{addr:#x}"),
        }
    };
    let mut lines = vec![
        format!(
            "guest fault: {} addr={:#x} slide={:#x}",
            r.kind, r.fault_addr, r.slide
        ),
        format!("  pc={}", sym(r.pc)),
        format!("  lr={}", sym(r.lr)),
        format!("  sp={:#x}", r.sp),
    ];
    for row in r.regs.chunks(4).enumerate() {
        let (i, chunk) = row;
        let text: Vec<String> = chunk
            .iter()
            .enumerate()
            .map(|(j, v)| format!("x{}={v:#x}", i * 4 + j))
            .collect();
        lines.push(format!("  {}", text.join(" ")));
    }
    lines
}

/// One-line panic description. Location is `file:line` of source, not data.
pub fn format_panic(location: &str, message: &str, thread: &str) -> String {
    let (pc, lr, slide) = guest_context();
    let mut s = format!(
        "PANIC thread={} at {} : {}",
        redact(thread),
        redact(location),
        redact(message)
    );
    if pc != 0 {
        s.push_str(&format!(
            " | guest pc={pc:#x} lr={lr:#x} slide={slide:#x} pc_unslid={:#x}",
            pc.wrapping_sub(slide)
        ));
    }
    s
}

// ------------------------------------------------- markers and rotation

/// Writes the crash marker the next launch reports. Best effort.
pub fn write_marker(path: &Path, text: &str) {
    if let Ok(mut f) = fs::File::create(path) {
        let _ = writeln!(f, "{}", redact(text));
        let _ = f.sync_all();
    }
}

/// Reads and removes the crash marker, if a previous run left one.
pub fn take_marker(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let _ = fs::remove_file(path);
    let t = truncate(text.trim());
    (!t.is_empty()).then_some(t)
}

/// If `path` exceeds `max_bytes`, moves it to `<path>.1` (replacing the old
/// one), so disk use stays below roughly twice the bound.
pub fn rotate_if_larger(path: &Path, max_bytes: u64) -> bool {
    let big = fs::metadata(path).map_or(false, |m| m.len() > max_bytes);
    if !big {
        return false;
    }
    let mut old = path.as_os_str().to_owned();
    old.push(".1");
    fs::rename(path, Path::new(&old)).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_urls_paths_headers() {
        let s = redact("failed GET https://a.example/x?t=1 at /data/user/0/app/f ok");
        assert_eq!(s, "failed GET <url> at <path> ok");
        assert!(redact("sent Authorization: Bearer abc").contains("<header redacted>"));
        assert!(!redact("sent Authorization: Bearer abc").contains("abc"));
        assert!(redact(&"x".repeat(2000)).len() < 410);
    }

    #[test]
    fn limiter_caps() {
        let l = RateLimiter::new();
        let v: Vec<_> = (0..5).map(|_| l.check("w", 3)).collect();
        assert_eq!(
            v,
            [
                Verdict::Emit,
                Verdict::Emit,
                Verdict::EmitFinal,
                Verdict::Suppress,
                Verdict::Suppress
            ]
        );
        assert_eq!(l.suppressed("w", 3), 2);
        assert_eq!(l.check("other", 3), Verdict::Emit);
    }

    #[test]
    fn nearest() {
        let s = vec![(0x100, "a".to_string()), (0x200, "b".to_string())];
        assert_eq!(nearest_symbol(&s, 0x210, 0x100), Some(("b", 0x10)));
        assert_eq!(nearest_symbol(&s, 0x50, 0x100), None);
        assert_eq!(nearest_symbol(&s, 0x900, 0x100), None);
    }

    #[test]
    fn fault_format() {
        let r = FaultReport {
            kind: "SEGV",
            fault_addr: 8,
            pc: 0x1_0000_0210,
            lr: 0x1_0000_0100,
            sp: 0x7000,
            regs: [1; 31],
            slide: 0x1_0000_0000,
        };
        let lines = format_fault(&r, &|a| (a == 0x210).then(|| ("_main".to_string(), 0x10)));
        assert!(lines[1].contains("(_main+0x10)"));
        assert!(lines[0].contains("addr=0x8"));
        assert_eq!(lines.len(), 4 + 8);
    }

    #[test]
    fn panic_line_and_marker_and_rotation() {
        set_guest_context(0x1000, 0x2000);
        set_guest_slide(0x800);
        let p = format_panic("src/a.rs:1:2", "boom at https://x.y/z", "main");
        assert!(p.contains("boom at <url>") && p.contains("pc_unslid=0x800"));
        set_guest_context(0, 0);

        let dir = std::env::temp_dir().join(format!("wg-diag-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let m = dir.join("crash.marker");
        write_marker(&m, "PANIC x");
        assert_eq!(take_marker(&m).as_deref(), Some("PANIC x"));
        assert!(take_marker(&m).is_none());

        let log = dir.join("l.log");
        fs::write(&log, vec![b'a'; 100]).unwrap();
        assert!(!rotate_if_larger(&log, 200));
        assert!(rotate_if_larger(&log, 50));
        assert!(!log.exists() && dir.join("l.log.1").exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
