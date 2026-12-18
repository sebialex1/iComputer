use crate::memory::GuestMemory;
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct StubArgs {
    pub name: String,
    pub args: [u64; 8],
    /// Return address (x30) at stub entry — the call site.
    pub call_site: u64,
    pub guest_pc: u64,
}

/// Outcome a stub handler may request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StubOutcome {
    Return(u64),
    Exit(i64),
}

pub type StubHandler = std::rc::Rc<
    std::cell::RefCell<dyn FnMut(&StubArgs, &mut GuestMemory, &mut Vec<u8>) -> StubOutcome>,
>;

/// Wrap a closure as a shareable stub handler.
pub fn stub_handler<F>(f: F) -> StubHandler
where
    F: FnMut(&StubArgs, &mut GuestMemory, &mut Vec<u8>) -> StubOutcome + 'static,
{
    std::rc::Rc::new(std::cell::RefCell::new(f))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StubCall {
    pub name: String,
    pub args: [u64; 8],
    pub call_site: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedImport {
    pub name: String,
    pub library: Option<String>,
    pub stub_addr: u64,
    pub known: bool,
}

/// Registry of explicit import stubs. Unknown imports are still assigned a
/// stub address by the loader so dispatch can fail precisely (symbol,
/// library, call site) instead of jumping into the void.
pub struct StubRegistry {
    handlers: HashMap<String, StubHandler>,
    pub log: Vec<StubCall>,
    pub stdout: Vec<u8>,
}

impl Default for StubRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl StubRegistry {
    pub fn new() -> Self {
        Self {
            handlers: HashMap::new(),
            log: Vec::new(),
            stdout: Vec::new(),
        }
    }

    pub fn with_builtins() -> Self {
        let mut r = Self::new();
        r.install_builtins();
        r
    }

    /// Register under every alias (with and without the Mach-O leading `_`).
    pub fn register(&mut self, name: &str, handler: StubHandler) {
        // std HashMap cannot clone Box<dyn FnMut>; register one canonical
        // entry and resolve aliases at lookup time instead (see `resolve`).
        self.handlers.insert(name.to_string(), handler);
    }

    pub fn has_handler(&self, name: &str) -> bool {
        if self.handlers.contains_key(name) {
            return true;
        }
        let stripped = name.strip_prefix('_').unwrap_or(name);
        if self.handlers.contains_key(stripped) {
            return true;
        }
        let underscored = format!("_{stripped}");
        self.handlers.contains_key(&underscored)
    }

    fn get_handler(&self, name: &str) -> Option<StubHandler> {
        if let Some(h) = self.handlers.get(name) {
            return Some(h.clone());
        }
        let stripped = name.strip_prefix('_').unwrap_or(name);
        if let Some(h) = self.handlers.get(stripped) {
            return Some(h.clone());
        }
        let underscored = format!("_{stripped}");
        self.handlers.get(&underscored).cloned()
    }

    pub fn dispatch(
        &mut self,
        name: &str,
        args: [u64; 8],
        call_site: u64,
        guest_pc: u64,
        memory: &mut GuestMemory,
    ) -> Option<StubOutcome> {
        self.log.push(StubCall {
            name: name.to_string(),
            args,
            call_site,
        });
        let handler = self.get_handler(name)?;
        let stub_args = StubArgs {
            name: name.to_string(),
            args,
            call_site,
            guest_pc,
        };
        let outcome = handler.borrow_mut()(&stub_args, memory, &mut self.stdout);
        Some(outcome)
    }

    pub fn install_builtins(&mut self) {
        // write(fd, buf, len) — Darwin/BSD semantics, capture = guest stdout.
        self.register(
            "write",
            stub_handler(|a: &StubArgs, mem: &mut GuestMemory, out: &mut Vec<u8>| {
                let (fd, buf, len) = (a.args[0], a.args[1], a.args[2] as usize);
                let bytes = mem.read_bytes(buf, len).unwrap_or_default();
                if fd == 1 || fd == 2 {
                    out.extend_from_slice(&bytes);
                    eprintln!(
                        "[wineglass:stub] write(fd={fd}, len={len}) {:?} call_site=0x{:x}",
                        String::from_utf8_lossy(&bytes),
                        a.call_site
                    );
                }
                StubOutcome::Return(len as u64)
            }),
        );
        // dyld's lazy-binding resolver: Wineglass pre-binds lazy slots, so this
        // should never be called. If guest code reaches it anyway, log loudly.
        self.register(
            "dyld_stub_binder",
            stub_handler(|a: &StubArgs, _, _| {
                eprintln!("[wineglass:stub] dyld_stub_binder reached call_site=0x{:x} (lazy binds are pre-resolved by the loader)", a.call_site);
                StubOutcome::Return(0)
            }),
        );
        self.register(
            "exit",
            stub_handler(|a: &StubArgs, _, _| StubOutcome::Exit(a.args[0] as i64)),
        );
        self.register(
            "_exit",
            stub_handler(|a: &StubArgs, _, _| StubOutcome::Exit(a.args[0] as i64)),
        );
        self.register(
            "__exit",
            stub_handler(|a: &StubArgs, _, _| StubOutcome::Exit(a.args[0] as i64)),
        );
        self.register(
            "putchar",
            stub_handler(|a: &StubArgs, _, out: &mut Vec<u8>| {
                out.push(a.args[0] as u8);
                eprintln!(
                    "[wineglass:stub] putchar({:?}) call_site=0x{:x}",
                    a.args[0] as u8 as char, a.call_site
                );
                StubOutcome::Return(a.args[0])
            }),
        );
        self.register(
            "puts",
            stub_handler(|a: &StubArgs, mem: &mut GuestMemory, out: &mut Vec<u8>| {
                let s = mem.read_cstring(a.args[0], 8192).unwrap_or_default();
                out.extend_from_slice(s.as_bytes());
                out.push(b'\n');
                eprintln!("[wineglass:stub] puts({s:?}) call_site=0x{:x}", a.call_site);
                StubOutcome::Return(0)
            }),
        );
        self.register(
            "printf",
            stub_handler(|a: &StubArgs, mem: &mut GuestMemory, out: &mut Vec<u8>| {
                let fmt = mem.read_cstring(a.args[0], 8192).unwrap_or_default();
                let mut text = String::new();
                let mut argi = 1usize;
                let mut chars = fmt.chars().peekable();
                while let Some(c) = chars.next() {
                    if c != '%' {
                        text.push(c);
                        continue;
                    }
                    // skip simple length modifiers (l, ll, h, z)
                    let mut spec = String::new();
                    while let Some(&n) = chars.peek() {
                        if "lhjz".contains(n) {
                            chars.next();
                        } else {
                            break;
                        }
                    }
                    match chars.next() {
                        Some('s') => {
                            let p = a.args.get(argi).copied().unwrap_or(0);
                            text.push_str(&mem.read_cstring(p, 8192).unwrap_or_default());
                        }
                        Some('d') | Some('i') => {
                            text.push_str(&format!(
                                "{}",
                                a.args.get(argi).copied().unwrap_or(0) as i64
                            ));
                        }
                        Some('u') => {
                            text.push_str(&format!("{}", a.args.get(argi).copied().unwrap_or(0)));
                        }
                        Some('c') => {
                            let v = a.args.get(argi).copied().unwrap_or(0) as u8;
                            text.push(v as char);
                        }
                        Some('%') => text.push('%'),
                        Some(other) => {
                            spec.push(other);
                            text.push('%');
                            text.push_str(&spec);
                        }
                        None => text.push('%'),
                    }
                    argi += 1;
                }
                out.extend_from_slice(text.as_bytes());
                eprintln!(
                    "[wineglass:stub] printf({text:?}) call_site=0x{:x}",
                    a.call_site
                );
                StubOutcome::Return(text.len() as u64)
            }),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::GuestMemory;

    #[test]
    fn write_stub_captures_guest_stdout() {
        let mut reg = StubRegistry::with_builtins();
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x1000);
        mem.write_bytes(0x1000, b"hello from iOS\n").unwrap();
        let out = reg
            .dispatch(
                "_write",
                [1, 0x1000, 15, 0, 0, 0, 0, 0],
                0x4000,
                0x4000,
                &mut mem,
            )
            .unwrap();
        assert_eq!(out, StubOutcome::Return(15));
        assert_eq!(String::from_utf8_lossy(&reg.stdout), "hello from iOS\n");
        assert_eq!(reg.log.len(), 1);
        assert_eq!(reg.log[0].name, "_write");
    }

    #[test]
    fn unknown_import_has_no_handler() {
        let reg = StubRegistry::with_builtins();
        assert!(!reg.has_handler("_definitely_not_a_real_symbol"));
        assert!(reg.has_handler("_write"));
        assert!(reg.has_handler("write"));
    }

    #[test]
    fn exit_stub_requests_exit() {
        let mut reg = StubRegistry::with_builtins();
        let mut mem = GuestMemory::new();
        let out = reg
            .dispatch("exit", [7, 0, 0, 0, 0, 0, 0, 0], 0, 0, &mut mem)
            .unwrap();
        assert_eq!(out, StubOutcome::Exit(7));
    }
}
