//! Read-only stdio for bundle assets and files in the virtual home directory.
use super::*;

struct File {
    bytes: Vec<u8>,
    pos: usize,
    eof: bool,
}

pub fn install(reg: &mut StubRegistry, state: Arc<Mutex<FrameworkState>>) {
    let files = Arc::new(Mutex::new(HashMap::<u64, File>::new()));
    let open = files.clone();
    let mut next = 0x50000000u64;
    reg.register(
        "fopen",
        stub_handler(move |a, mem, _| {
            let path = mem.read_cstring(a.args[0], 4096).unwrap_or_default();
            let mode = mem.read_cstring(a.args[1], 16).unwrap_or_default();
            let g = state.lock().unwrap();
            let bytes = g.container.as_ref().and_then(|c| {
                if !matches!(mode.as_str(), "r" | "rb") {
                    return None;
                }
                if path.starts_with("/home/") {
                    let p = c.file(&path)?;
                    if p.metadata().ok()?.len() > 64 * 1024 * 1024 {
                        return None;
                    }
                    return std::fs::read(p).ok();
                }
                c.files
                    .get(
                        path.strip_prefix("/app/")
                            .unwrap_or(&path)
                            .trim_start_matches("./"),
                    )
                    .cloned()
            });
            eprintln!(
                "[wineglass:stdio] fopen({path:?},{mode:?}) {} bytes",
                bytes.as_ref().map_or(0, Vec::len)
            );
            let Some(bytes) = bytes else {
                return StubOutcome::Return(0);
            };
            let mut files = open.lock().unwrap();
            if files.len() >= 256
                || files.values().map(|f| f.bytes.len()).sum::<usize>() + bytes.len()
                    > 128 * 1024 * 1024
            {
                return StubOutcome::Return(0);
            }
            next += 16;
            files.insert(
                next,
                File {
                    bytes,
                    pos: 0,
                    eof: false,
                },
            );
            StubOutcome::Return(next)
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
                    return StubOutcome::Return(if files.remove(&id).is_some() {
                        0
                    } else {
                        u64::MAX
                    });
                }
                let Some(f) = files.get_mut(&id) else {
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
