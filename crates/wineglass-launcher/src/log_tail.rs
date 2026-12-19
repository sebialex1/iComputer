use std::{
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const READ_LIMIT: usize = 16 * 1024;
const REPLAY_LIMIT: u64 = 128 * 1024;
const LOG_START_WINDOW_MS: u64 = 30_000;
const LOG_SCAN_LIMIT: usize = 16_384;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LogTarget {
    pub pid: u32,
    pub started_ms: u64,
}

impl LogTarget {
    pub fn enabled(enabled: bool, pid: u32, started: SystemTime) -> Option<Self> {
        (enabled && pid != 0).then(|| Self {
            pid,
            started_ms: started
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
        })
    }

    pub fn decode(arg: &str) -> Option<Self> {
        let (pid, started) = arg.split_once(':')?;
        if !pid.bytes().all(|b| b.is_ascii_digit()) || !started.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let target = Self {
            pid: pid.parse().ok()?,
            started_ms: started.parse().ok()?,
        };
        (target.pid != 0 && target.started_ms > 0).then_some(target)
    }

    pub fn encode(self) -> String {
        format!("{}:{}", self.pid, self.started_ms)
    }

    fn accepts(self, name: &str) -> bool {
        let p = name
            .strip_prefix("launch-")
            .and_then(|n| n.strip_suffix(".log"))
            .and_then(|n| n.rsplit_once('-'));
        let Some((stamp, pid)) = p else {
            return false;
        };
        let Ok(stamp) = stamp.parse::<u64>() else {
            return false;
        };
        pid == self.pid.to_string()
            && (self.started_ms..=self.started_ms.saturating_add(LOG_START_WINDOW_MS))
                .contains(&stamp)
    }

    fn find(self, dir: &Path) -> io::Result<Option<PathBuf>> {
        let entries = match fs::read_dir(dir) {
            Ok(v) => v,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let mut matching = None;
        for (i, entry) in entries.enumerate() {
            if i >= LOG_SCAN_LIMIT {
                return Err(io::Error::other(
                    "Too many files in the local log directory",
                ));
            }
            let entry = entry?;
            if !entry.file_name().to_str().is_some_and(|s| self.accepts(s)) {
                continue;
            }
            if !entry.file_type()?.is_file() {
                continue;
            } // Do not follow symlink entries.
            if matching.is_some() {
                return Err(io::Error::other(
                    "More than one log matched the launched runtime",
                ));
            }
            matching = Some(entry.path());
        }
        Ok(matching)
    }
}

#[derive(Default)]
enum Escape {
    #[default]
    Text,
    Leader,
    Csi,
    String,
    StringEsc,
}

pub struct LogTail {
    target: LogTarget,
    file: Option<File>,
    escaped: Escape,
    utf8_remainder: Vec<u8>,
    last_line: String,
    finished: bool,
    drained: bool,
}
impl LogTail {
    pub fn new(target: LogTarget) -> Self {
        Self {
            target,
            file: None,
            escaped: Escape::Text,
            utf8_remainder: Vec::new(),
            last_line: String::new(),
            finished: false,
            drained: true,
        }
    }

    pub fn worker_finished(&self) -> bool {
        self.finished
    }

    pub fn attached(&self) -> bool {
        self.file.is_some()
    }

    pub fn drained(&self) -> bool {
        self.drained
    }

    pub fn poll(&mut self, dir: &Path) -> io::Result<String> {
        if self.file.is_none() {
            let Some(name) = self.target.find(dir)? else {
                return Ok(String::new());
            };
            let mut file = File::open(name)?;
            let previous = file.metadata()?.len().saturating_sub(REPLAY_LIMIT);
            if previous > 0 {
                file.seek(SeekFrom::Start(previous))?;
            }
            self.file = Some(file);
        }
        let mut buffer = [0; READ_LIMIT];
        let count = self.file.as_mut().expect("opened file").read(&mut buffer)?;
        self.drained = count == 0;
        if count == 0 {
            return Ok(String::new());
        }
        let mut bytes = std::mem::take(&mut self.utf8_remainder);
        bytes.extend_from_slice(&buffer[..count]);
        let complete = match std::str::from_utf8(&bytes) {
            Err(e) if e.error_len().is_none() => {
                self.utf8_remainder
                    .extend_from_slice(&bytes[e.valid_up_to()..]);
                &bytes[..e.valid_up_to()]
            }
            _ => bytes.as_slice(),
        };
        let mut output = String::new();
        for ch in String::from_utf8_lossy(complete).chars() {
            if let Some(ch) = self.sanitize(ch) {
                output.push(ch);
                if ch == '\n' {
                    self.finished |= self.last_line.starts_with("Worker exit code: ")
                        || self.last_line.starts_with("Worker exit status: ")
                        || self.last_line.starts_with("Worker signal: ");
                    self.last_line.clear();
                } else if self.last_line.len() < 128 {
                    self.last_line.push(ch);
                }
            }
        }
        Ok(output)
    }

    fn sanitize(&mut self, c: char) -> Option<char> {
        use Escape::*;
        if c == '\n' {
            self.escaped = Text;
            return Some(c);
        }
        self.escaped = match self.escaped {
            Text => match c {
                '\u{001b}' => Leader,
                '\u{009b}' => Csi,
                '\u{0090}' | '\u{009d}' | '\u{009e}' | '\u{009f}' => String,
                _ => {
                    let invisible = matches!(c,'\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}');
                    return (!invisible && (!c.is_control() || c == '\t')).then_some(c);
                }
            },
            Leader => match c {
                '[' => Csi,
                ']' | 'P' | '^' | '_' => String,
                '\u{001b}' => Leader,
                _ => Text,
            },
            Csi => {
                if ('@'..='~').contains(&c) {
                    Text
                } else {
                    Csi
                }
            }
            String => match c {
                '\u{0007}' | '\u{009c}' => Text,
                '\u{001b}' => StringEsc,
                _ => String,
            },
            StringEsc => {
                if c == '\\' {
                    Text
                } else {
                    String
                }
            }
        };
        None
    }
}
