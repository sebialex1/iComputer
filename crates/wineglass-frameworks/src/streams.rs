//! Read-only stdio for bundle assets and files in the virtual home directory.
use super::*;

struct File {
    bytes: Arc<Vec<u8>>,
    pos: usize,
    eof: bool,
}

#[derive(Default)]
struct OpenFiles {
    entries: HashMap<u64, File>,
    logical_bytes: usize,
}

impl OpenFiles {
    fn insert(&mut self, id: u64, bytes: Arc<Vec<u8>>) -> bool {
        if self.entries.len() >= 256 || bytes.len() > 128 * 1024 * 1024 - self.logical_bytes {
            return false;
        }
        // Keep the existing logical quota even when two handles share bytes.
        self.logical_bytes += bytes.len();
        self.entries.insert(
            id,
            File {
                bytes,
                pos: 0,
                eof: false,
            },
        );
        true
    }

    fn close(&mut self, id: u64) -> bool {
        let Some(file) = self.entries.remove(&id) else {
            return false;
        };
        self.logical_bytes -= file.bytes.len();
        true
    }
}

pub fn install(reg: &mut StubRegistry, state: Arc<Mutex<FrameworkState>>) {
    let files = Arc::new(Mutex::new(OpenFiles::default()));
    let open = files.clone();
    let mut next = 0x50000000u64;
    let trace_paths = std::env::var_os("WINEGLASS_STDIO_TRACE").is_some_and(|value| value == "1");
    reg.register(
        "fopen",
        stub_handler(move |a, mem, _| {
            let path = mem.read_cstring(a.args[0], 4096).unwrap_or_default();
            let mode = mem.read_cstring(a.args[1], 16).unwrap_or_default();
            let mut g = state.lock().unwrap();
            let from_home = path.starts_with("/home/");
            let kind = if from_home {
                resource_phase_profile::Kind::HostFopen
            } else {
                resource_phase_profile::Kind::BundleFopen
            };
            let started = g.resource_phase_profile.start(kind);
            let bytes = g.container.as_ref().and_then(|c| {
                if !matches!(mode.as_str(), "r" | "rb") {
                    return None;
                }
                if from_home {
                    let p = c.file(&path)?;
                    if p.metadata().ok()?.len() > 64 * 1024 * 1024 {
                        return None;
                    }
                    return std::fs::read(p).ok().map(Arc::new);
                }
                c.files
                    .get(
                        path.strip_prefix("/app/")
                            .unwrap_or(&path)
                            .trim_start_matches("./"),
                    )
                    .cloned()
            });
            if bytes.is_some()
                && g.container
                    .as_ref()
                    .is_some_and(|c| c.id == "com.mediocre.smashhit")
            {
                g.pending_sound = path
                    .strip_prefix("/app/")
                    .filter(|p| p.ends_with(".ogg") && !p.starts_with("data/music/"))
                    .map(str::to_owned);
                g.pending_texture = path
                    .strip_prefix("/app/")
                    .filter(|p| p.ends_with(".mtx") || p.ends_with(".png"))
                    .map(str::to_owned);
            }
            let len = bytes.as_ref().map_or(0, |bytes| bytes.len());
            let handle = if bytes.is_some_and(|bytes| open.lock().unwrap().insert(next + 16, bytes))
            {
                next += 16;
                next
            } else {
                0
            };
            g.resource_phase_profile
                .record(kind, started, len as u64, 0, handle != 0);
            drop(g);
            if trace_paths {
                eprintln!(
                    "[wineglass:stdio] fopen({path:?},{mode:?}) {len} bytes, ok={}",
                    handle != 0
                );
            }
            StubOutcome::Return(handle)
        }),
    );
    for name in [
        "fread", "fseek", "fseeko", "ftell", "ftello", "rewind", "fclose", "feof", "ferror",
        "fgets",
    ] {
        let table = files.clone();
        reg.register(
            name,
            stub_handler(move |a, mem, _| {
                let [x, y, z, t, ..] = a.args;
                let mut files = table.lock().unwrap();
                let id = match name {
                    "fread" => t,
                    "fgets" => z,
                    _ => x,
                };
                if name == "fclose" {
                    return StubOutcome::Return(if files.close(id) { 0 } else { u64::MAX });
                }
                let Some(f) = files.entries.get_mut(&id) else {
                    return StubOutcome::Return(0);
                };
                let remaining = f.bytes.get(f.pos..).unwrap_or_default();
                StubOutcome::Return(match name {
                    "ftell" | "ftello" => f.pos as u64,
                    "feof" => f.eof as u64,
                    "ferror" => 0,
                    "rewind" => {
                        f.pos = 0;
                        f.eof = false;
                        0
                    }
                    "fseek" | "fseeko" => {
                        let base = match z {
                            0 => 0,
                            1 => f.pos,
                            2 => f.bytes.len(),
                            _ => return StubOutcome::Return(u64::MAX),
                        };
                        let Some(pos) = base.checked_add_signed(y as isize) else {
                            return StubOutcome::Return(u64::MAX);
                        };
                        f.pos = pos;
                        f.eof = false;
                        0
                    }
                    "fgets" => {
                        if remaining.is_empty() {
                            f.eof = true;
                            return StubOutcome::Return(0);
                        }
                        if y as i32 <= 0 {
                            return StubOutcome::Return(0);
                        }
                        let n = (y as usize - 1).min(
                            remaining
                                .iter()
                                .position(|&b| b == 10)
                                .map_or(remaining.len(), |i| i + 1),
                        );
                        if mem.write_bytes(x, &remaining[..n]).is_err()
                            || mem.write_bytes(x.wrapping_add(n as u64), &[0]).is_err()
                        {
                            return StubOutcome::Return(0);
                        }
                        f.pos += n;
                        x
                    }
                    _ => {
                        if y == 0 {
                            return StubOutcome::Return(0);
                        }
                        let requested = y.saturating_mul(z) as usize;
                        let n = remaining.len().min(requested);
                        if mem.write_bytes(x, &remaining[..n]).is_err() {
                            return StubOutcome::Return(0);
                        }
                        f.pos += n;
                        f.eof |= n < requested;
                        n as u64 / y
                    }
                })
            }),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::BTreeMap, time::Duration};

    fn call(reg: &mut StubRegistry, mem: &mut GuestMemory, name: &str, a: [u64; 8]) -> u64 {
        match reg.dispatch(name, a, 0, 0, 0, mem) {
            Some(StubOutcome::Return(value)) => value,
            result => panic!("unexpected {name} result: {result:?}"),
        }
    }

    #[test]
    fn bundle_open_profiles_aggregate_counts_and_preserves_independent_cursors() {
        let state = Arc::new(Mutex::new(FrameworkState::new()));
        let asset = Arc::new(b"abcdef".to_vec());
        state.lock().unwrap().container = Some(AppContainer {
            landscape: false,
            hidden: false,
            id: "org.example.stream-test".into(),
            root: "unused".into(),
            files: BTreeMap::from([("secret-fixture".into(), Arc::clone(&asset))]),
        });
        let mut reg = StubRegistry::with_builtins();
        install(&mut reg, state.clone());
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 4096);
        mem.write_bytes(0x1000, b"/app/secret-fixture\0").unwrap();
        mem.write_bytes(0x1100, b"rb\0").unwrap();
        state.lock().unwrap().begin_resource_phase_profile(true);
        let mut open_args = [0; 8];
        open_args[..2].copy_from_slice(&[0x1000, 0x1100]);
        let a = call(&mut reg, &mut mem, "fopen", open_args);
        let b = call(&mut reg, &mut mem, "fopen", open_args);
        assert!(a != 0 && b != 0 && a != b);
        assert_eq!(Arc::strong_count(&asset), 4);
        assert_eq!(
            call(&mut reg, &mut mem, "fread", [0x1200, 1, 2, a, 0, 0, 0, 0]),
            2
        );
        assert_eq!(&mem.read_bytes(0x1200, 2).unwrap(), b"ab");
        assert_eq!(
            call(&mut reg, &mut mem, "ftell", [a, 0, 0, 0, 0, 0, 0, 0]),
            2
        );
        assert_eq!(
            call(&mut reg, &mut mem, "ftell", [b, 0, 0, 0, 0, 0, 0, 0]),
            0
        );
        assert_eq!(
            call(&mut reg, &mut mem, "fclose", [a, 0, 0, 0, 0, 0, 0, 0]),
            0
        );
        assert_eq!(
            call(&mut reg, &mut mem, "fread", [0x1200, 1, 1, b, 0, 0, 0, 0]),
            1
        );
        assert_eq!(&mem.read_bytes(0x1200, 1).unwrap(), b"a");
        assert_eq!(Arc::strong_count(&asset), 3);
        let report = state
            .lock()
            .unwrap()
            .finish_resource_phase_profile(Duration::from_millis(100))
            .expect("bundle opens are part of the resource profile")
            .to_string();
        assert!(report.contains("bundle_fopen=2/2/2,in_bytes=12"));
        assert!(!report.contains("secret-fixture"));
    }

    #[test]
    fn shared_bundle_handles_preserve_both_quotas_and_release_budget() {
        let bytes = Arc::new(vec![0; 1024 * 1024]);
        let empty = Arc::new(Vec::new());
        let mut files = OpenFiles::default();
        for id in 0..128 {
            assert!(files.insert(id, Arc::clone(&bytes)));
        }
        assert!(!files.insert(128, Arc::clone(&bytes)));
        assert_eq!(files.logical_bytes, 128 * 1024 * 1024);
        for id in 128..256 {
            assert!(files.insert(id, Arc::clone(&empty)));
        }
        assert!(!files.insert(256, Arc::clone(&empty)));
        assert!(!files.close(256));
        assert!(files.close(0));
        assert!(files.insert(256, Arc::clone(&bytes)));
        assert_eq!(files.logical_bytes, 128 * 1024 * 1024);
    }
}
