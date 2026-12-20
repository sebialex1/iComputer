//! The in-app log view.
//!
//! Reads the tail of the launcher's own log file — the same file
//! `crate::wlog!` appends to — and strips terminal escape sequences, so a log
//! written for logcat reads as plain text on a phone.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// How much of the end of the log the viewer loads. Enough for a session's
/// worth of startup and a launch, small enough to hold in memory.
pub(crate) const TAIL_LIMIT: u64 = 256 * 1024;

/// Reads up to `max` bytes from the end of `path`, starting at a line boundary
/// when the file is longer than the limit.
pub(crate) fn read_tail(path: &Path, max: u64) -> std::io::Result<String> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let truncated = len > max;
    if truncated {
        file.seek(SeekFrom::Start(len - max))?;
    }
    let mut bytes = Vec::new();
    file.take(max).read_to_end(&mut bytes)?;
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if truncated {
        // The first line is probably cut in half; drop it rather than show a
        // fragment that looks like a whole entry.
        if let Some(newline) = text.find('\n') {
            text.drain(..=newline);
        }
    }
    Ok(strip_ansi(&text))
}

#[derive(Clone, Copy, Default)]
enum Escape {
    #[default]
    Text,
    Leader,
    Csi,
    String,
    StringEsc,
}

/// Removes ANSI control sequences, invisible formatting characters and control
/// bytes, keeping tabs and newlines.
pub(crate) fn strip_ansi(input: &str) -> String {
    let mut state = Escape::Text;
    let mut out = String::with_capacity(input.len());
    for c in input.chars() {
        if c == '\n' {
            state = Escape::Text;
            out.push(c);
            continue;
        }
        state = match state {
            Escape::Text => match c {
                '\u{001b}' => Escape::Leader,
                '\u{009b}' => Escape::Csi,
                '\u{0090}' | '\u{009d}' | '\u{009e}' | '\u{009f}' => Escape::String,
                _ => {
                    let invisible = matches!(
                        c,
                        '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}'
                    );
                    if !invisible && (!c.is_control() || c == '\t') {
                        out.push(c);
                    }
                    Escape::Text
                }
            },
            Escape::Leader => match c {
                '[' => Escape::Csi,
                ']' | 'P' | '^' | '_' => Escape::String,
                '\u{001b}' => Escape::Leader,
                _ => Escape::Text,
            },
            Escape::Csi => {
                if ('@'..='~').contains(&c) {
                    Escape::Text
                } else {
                    Escape::Csi
                }
            }
            Escape::String => match c {
                '\u{0007}' | '\u{009c}' => Escape::Text,
                '\u{001b}' => Escape::StringEsc,
                _ => Escape::String,
            },
            Escape::StringEsc => {
                if c == '\\' {
                    Escape::Text
                } else {
                    Escape::String
                }
            }
        };
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colour_codes_and_cursor_moves_are_removed() {
        let raw = "\u{1b}[32mlaunching\u{1b}[0m app\r\n\u{1b}[2Kdone";
        assert_eq!(strip_ansi(raw), "launching app\ndone");
    }

    #[test]
    fn plain_text_and_tabs_survive() {
        assert_eq!(strip_ansi("a\tb\nc"), "a\tb\nc");
    }
}
