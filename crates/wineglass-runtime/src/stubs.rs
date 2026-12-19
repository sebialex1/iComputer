mod libcxx;
use crate::memory::GuestMemory;
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct StubArgs {
    pub name: String,
    pub args: [u64; 8],
    /// Scalar FP/SIMD argument registers d0..d7 (raw 64-bit bits).
    pub fp: [u64; 8],
    /// Return address (x30) at stub entry — the call site.
    pub call_site: u64,
    pub guest_pc: u64,
    /// Guest stack pointer at stub entry (Darwin variadic args live here).
    pub sp: u64,
    /// Full guest register file at stub entry (x0..x30) for libobjc
    /// `*_xN` specialized symbols whose operand lives in register N.
    pub all_regs: [u64; 31],
    /// Stub-address -> import symbol name map (for resolving data-symbol
    /// values such as `_OBJC_CLASS_$_UIWindow` that the loader points at
    /// stub addresses).
    pub addr_names: std::sync::Arc<std::collections::HashMap<u64, String>>,
}

/// Outcome a stub handler may request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StubOutcome {
    Sort,
    Return(u64),
    ReturnFloat(u64),
    /// Return four scalar FP registers (d0..d3) — e.g. CGRect returns
    /// (origin.x, origin.y, width, height) as doubles.
    ReturnRect([u64; 4]),
    /// Return a register pair (x0, x1) — e.g. Swift Optional<T> results
    /// (payload in x0, tag in x1) and two-word struct returns.
    Return2(u64, u64),
    /// Return a register triple (x0, x1, x2) — 24-byte struct returns
    /// such as Swift `Decimal` by value.
    Return3(u64, u64, u64),
    /// Tail-call into a guest function address (e.g. guest-registered ObjC IMP),
    /// keeping `x0..x7`, `d0..d7`, and `x30` intact so `ret` returns to caller.
    CallGuest(u64),
    /// Tail-call a guest function with explicit x0..x7 register values
    /// (x30 still returns to the stub caller's continuation).
    CallGuestWithArgs(u64, [u64; 8]),
    Exit(i64),
}

pub type StubHandler = std::sync::Arc<
    std::sync::Mutex<dyn FnMut(&StubArgs, &mut GuestMemory, &mut Vec<u8>) -> StubOutcome + Send>,
>;

/// Wrap a closure as a shareable stub handler.
pub fn stub_handler<F>(f: F) -> StubHandler
where
    F: FnMut(&StubArgs, &mut GuestMemory, &mut Vec<u8>) -> StubOutcome + Send + 'static,
{
    std::sync::Arc::new(std::sync::Mutex::new(f))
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
    addr_names: std::sync::Arc<HashMap<u64, String>>,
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
            addr_names: std::sync::Arc::new(HashMap::new()),
        }
    }

    pub fn with_builtins() -> Self {
        let mut r = Self::new();
        r.install_builtins();
        r
    }

    /// Record stub-address -> symbol mappings (called by the loader with
    /// the resolved import plan) so handlers can resolve data-symbol
    /// class pointers (`_OBJC_CLASS_$_*`) back to names.
    pub fn set_resolved_imports(&mut self, resolved: &[ResolvedImport]) {
        self.addr_names = std::sync::Arc::new(
            resolved
                .iter()
                .map(|r| (r.stub_addr, r.name.clone()))
                .collect(),
        );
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
        sp: u64,
        memory: &mut GuestMemory,
    ) -> Option<StubOutcome> {
        self.dispatch_fp(name, args, [0; 8], call_site, guest_pc, sp, [0; 31], memory)
    }

    pub fn dispatch_fp(
        &mut self,
        name: &str,
        args: [u64; 8],
        fp: [u64; 8],
        call_site: u64,
        guest_pc: u64,
        sp: u64,
        all_regs: [u64; 31],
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
            fp,
            call_site,
            guest_pc,
            sp,
            all_regs,
            addr_names: self.addr_names.clone(),
        };
        let outcome = handler.lock().unwrap()(&stub_args, memory, &mut self.stdout);
        Some(outcome)
    }

    pub fn install_builtins(&mut self) {
        self.register("qsort", stub_handler(|_, _, _| StubOutcome::Sort));
        // One guest thread. Track recursive mutex ownership and Darwin errors.
        let locks = std::sync::Arc::new(std::sync::Mutex::new(HashMap::<u64, (u32, u32)>::new()));
        for name in [
            "pthread_mutexattr_init",
            "pthread_mutexattr_settype",
            "pthread_mutex_init",
            "pthread_mutex_destroy",
            "pthread_mutex_lock",
            "pthread_mutex_trylock",
            "pthread_mutex_unlock",
        ] {
            let locks = locks.clone();
            self.register(
                name,
                stub_handler(move |a, mem, _| {
                    let mut locks = locks.lock().unwrap();
                    let [ptr, arg, ..] = a.args;
                    if !mem.is_mapped(ptr, 4) {
                        return StubOutcome::Return(22);
                    }
                    let (kind, depth) = locks.get(&ptr).copied().unwrap_or_default();
                    let status = match name {
                        "pthread_mutexattr_init" => {
                            let _ = mem.write_u32(ptr, 0);
                            0
                        }
                        "pthread_mutexattr_settype" if arg <= 3 => {
                            let _ = mem.write_u32(ptr, arg as u32);
                            0
                        }
                        "pthread_mutex_init" => {
                            let ty = if arg == 0 {
                                0
                            } else {
                                mem.read_u32(arg).unwrap_or(0)
                            };
                            locks.insert(ptr, (ty, 0));
                            0
                        }
                        "pthread_mutex_destroy" if depth != 0 => 16,
                        "pthread_mutex_destroy" => {
                            locks.remove(&ptr);
                            0
                        }
                        "pthread_mutex_unlock" if depth == 0 => 1,
                        "pthread_mutex_unlock" => {
                            locks.insert(ptr, (kind, depth - 1));
                            0
                        }
                        "pthread_mutex_lock" | "pthread_mutex_trylock"
                            if kind == 2 || depth == 0 =>
                        {
                            locks.insert(ptr, (kind, depth + 1));
                            0
                        }
                        "pthread_mutex_trylock" => 16,
                        "pthread_mutex_lock" => 11,
                        _ => 22,
                    };
                    StubOutcome::Return(status)
                }),
            );
        }
        // Per-process Park-Miller state for libc rand/srand.
        let seed = std::sync::Arc::new(std::sync::Mutex::new(1u32));
        let setter = seed.clone();
        self.register(
            "srand",
            stub_handler(move |a, _, _| {
                *setter.lock().unwrap() = a.args[0] as u32;
                StubOutcome::Return(0)
            }),
        );
        self.register(
            "rand",
            stub_handler(move |_, _, _| {
                let mut s = seed.lock().unwrap();
                let x = if *s == 0 { 123459876 } else { *s };
                *s = ((x as u64 * 16807) % 2147483647) as u32;
                StubOutcome::Return(*s as u64)
            }),
        );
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
                let mut idx = 0usize; // variadic index: 0 -> first vararg
                let text = format_guest(&fmt, mem, &mut |m: &GuestMemory| {
                    let v = stack_variadic_arg(a, m, idx);
                    idx += 1;
                    v
                });
                out.extend_from_slice(text.as_bytes());
                eprintln!(
                    "[wineglass:stub] printf({text:?}) call_site=0x{:x}",
                    a.call_site
                );
                StubOutcome::Return(text.len() as u64)
            }),
        );
        for symbol in ["snprintf", "vsnprintf", "sprintf"] {
            self.register(
                symbol,
                stub_handler(
                    move |a: &StubArgs, mem: &mut GuestMemory, _out: &mut Vec<u8>| {
                        let (dst, cap, fmt_ptr) = if symbol == "sprintf" {
                            (a.args[0], usize::MAX, a.args[1])
                        } else {
                            (a.args[0], a.args[1] as usize, a.args[2])
                        };
                        let fmt = mem.read_cstring(fmt_ptr, 8192).unwrap_or_default();
                        let mut idx = 0usize;
                        let text = format_guest(&fmt, mem, &mut |m: &GuestMemory| {
                            let v = if symbol == "vsnprintf" {
                                m.read_u64(a.args[3].wrapping_add(idx as u64 * 8))
                                    .unwrap_or(0)
                            } else {
                                stack_variadic_arg(a, m, idx)
                            };
                            idx += 1;
                            v
                        });
                        if cap > 0 && dst != 0 {
                            let n = text.len().min(cap - 1);
                            let _ = mem.write_bytes(dst, &text.as_bytes()[..n]);
                            let _ = mem.write_bytes(dst + n as u64, &[0]);
                        }
                        eprintln!(
                            "[wineglass:stub] snprintf -> {text:?} call_site=0x{:x}",
                            a.call_site
                        );
                        StubOutcome::Return(text.len() as u64)
                    },
                ),
            );
        }
        // ---- string / memory stubs (phase 2) ----
        self.register(
            "strstr",
            stub_handler(|a, mem, _| {
                let bytes =
                    |p| guest_strlen(mem, p).and_then(|n| mem.read_bytes(p, n as usize).ok());
                let found = bytes(a.args[0])
                    .zip(bytes(a.args[1]))
                    .and_then(|(text, pattern)| {
                        if pattern.is_empty() {
                            Some(0)
                        } else {
                            text.windows(pattern.len()).position(|v| v == pattern)
                        }
                    });
                StubOutcome::Return(found.map_or(0, |i| a.args[0] + i as u64))
            }),
        );
        self.register(
            "strlen",
            stub_handler(|a: &StubArgs, mem: &mut GuestMemory, _o| {
                StubOutcome::Return(guest_strlen(mem, a.args[0]).unwrap_or(0))
            }),
        );
        self.register(
            "strcmp",
            stub_handler(|a: &StubArgs, mem: &mut GuestMemory, _o| {
                StubOutcome::Return(guest_strcmp(mem, a.args[0], a.args[1]) as u64)
            }),
        );
        self.register(
            "strncmp",
            stub_handler(|a: &StubArgs, mem: &mut GuestMemory, _o| {
                StubOutcome::Return(guest_strncmp(mem, a.args[0], a.args[1], a.args[2]) as u64)
            }),
        );
        self.register(
            "strcpy",
            stub_handler(|a: &StubArgs, mem: &mut GuestMemory, _o| {
                let dst = a.args[0];
                let mut cur = a.args[1];
                loop {
                    let b = mem.read_bytes(cur, 1).unwrap_or_else(|_| vec![0]);
                    let _ = mem.write_bytes(dst + (cur - a.args[1]), &b);
                    if b[0] == 0 {
                        break;
                    }
                    cur += 1;
                }
                StubOutcome::Return(dst)
            }),
        );
        self.register(
            "strncpy",
            stub_handler(|a: &StubArgs, mem: &mut GuestMemory, _o| {
                let (dst, src, n) = (a.args[0], a.args[1], a.args[2]);
                for i in 0..n {
                    let b = mem.read_bytes(src + i, 1).map(|v| v[0]).unwrap_or(0);
                    let _ = mem.write_bytes(dst + i, &[b]);
                    if b == 0 {
                        // pad remainder with zeros
                        if i + 1 < n {
                            let pad = vec![0u8; (n - i - 1) as usize];
                            let _ = mem.write_bytes(dst + i + 1, &pad);
                        }
                        break;
                    }
                }
                StubOutcome::Return(dst)
            }),
        );
        self.register(
            "strcat",
            stub_handler(|a: &StubArgs, mem: &mut GuestMemory, _o| {
                let dst = a.args[0];
                let dlen = guest_strlen(mem, dst).unwrap_or(0);
                let mut cur = a.args[1];
                loop {
                    let b = mem.read_bytes(cur, 1).unwrap_or_else(|_| vec![0]);
                    let _ = mem.write_bytes(dst + dlen + (cur - a.args[1]), &b);
                    if b[0] == 0 {
                        break;
                    }
                    cur += 1;
                }
                StubOutcome::Return(dst)
            }),
        );
        self.register(
            "memcpy",
            stub_handler(|a: &StubArgs, mem: &mut GuestMemory, _o| {
                let (dst, src, n) = (a.args[0], a.args[1], a.args[2] as usize);
                let data = mem.read_bytes(src, n).unwrap_or_default();
                let _ = mem.write_bytes(dst, &data);
                StubOutcome::Return(dst)
            }),
        );
        self.register(
            "memmove",
            stub_handler(|a: &StubArgs, mem: &mut GuestMemory, _o| {
                let (dst, src, n) = (a.args[0], a.args[1], a.args[2] as usize);
                let data = mem.read_bytes(src, n).unwrap_or_default();
                let _ = mem.write_bytes(dst, &data);
                StubOutcome::Return(dst)
            }),
        );
        self.register(
            "bzero",
            stub_handler(|a, mem, _| {
                let [dst, n, ..] = a.args;
                if mem.is_mapped(dst, n) {
                    for i in (0..n).step_by(4096) {
                        let _ = mem.write_bytes(dst + i, &[0; 4096][..(n - i).min(4096) as usize]);
                    }
                }
                StubOutcome::Return(0)
            }),
        );
        self.register(
            "memset_pattern16",
            stub_handler(|a, mem, _| {
                let [dst, pattern, n, ..] = a.args;
                if let Ok(bytes) = mem.read_bytes(pattern, 16) {
                    if mem.is_mapped(dst, n) {
                        let block = bytes.repeat(256);
                        for i in (0..n).step_by(4096) {
                            let _ = mem.write_bytes(dst + i, &block[..(n - i).min(4096) as usize]);
                        }
                    }
                }
                StubOutcome::Return(0)
            }),
        );
        self.register(
            "memset",
            stub_handler(|a: &StubArgs, mem: &mut GuestMemory, _o| {
                let (dst, c, n) = (a.args[0], a.args[1] as u8, a.args[2] as usize);
                if mem.is_mapped(dst, n as u64) {
                    for i in (0..n).step_by(4096) {
                        let _ = mem.write_bytes(dst + i as u64, &[c; 4096][..(n - i).min(4096)]);
                    }
                }
                StubOutcome::Return(dst)
            }),
        );
        self.register(
            "memcmp",
            stub_handler(|a: &StubArgs, mem: &mut GuestMemory, _o| {
                let (p, q, n) = (a.args[0], a.args[1], a.args[2] as usize);
                let x = mem.read_bytes(p, n).unwrap_or_default();
                let y = mem.read_bytes(q, n).unwrap_or_default();
                let mut r: i64 = 0;
                for i in 0..n.min(x.len()).min(y.len()) {
                    if x[i] != y[i] {
                        r = x[i] as i64 - y[i] as i64;
                        break;
                    }
                }
                StubOutcome::Return(r as u64)
            }),
        );
        self.register(
            "memchr",
            stub_handler(|a: &StubArgs, mem: &mut GuestMemory, _o| {
                let (ptr, c, n) = (a.args[0], a.args[1] as u8, a.args[2] as usize);
                let data = mem.read_bytes(ptr, n).unwrap_or_default();
                match data.iter().position(|b| *b == c) {
                    Some(i) => StubOutcome::Return(ptr + i as u64),
                    None => StubOutcome::Return(0),
                }
            }),
        );
        self.register(
            "atoi",
            stub_handler(|a, mem, _| {
                let s = mem.read_cstring(a.args[0], 128).unwrap_or_default();
                let text = s.trim_start();
                let digits = text.strip_prefix(['-', '+']).unwrap_or(text);
                let val = digits
                    .bytes()
                    .take_while(u8::is_ascii_digit)
                    .fold(0u32, |n, b| {
                        n.wrapping_mul(10).wrapping_add((b - b'0') as u32)
                    });
                StubOutcome::Return(if text.starts_with('-') {
                    val.wrapping_neg()
                } else {
                    val
                } as u64)
            }),
        );
        self.register(
            "strtod",
            stub_handler(|a: &StubArgs, mem: &mut GuestMemory, _o| {
                let s = mem.read_cstring(a.args[0], 128).unwrap_or_default();
                let v: f64 = s.trim().parse().unwrap_or(0.0);
                StubOutcome::ReturnFloat(v.to_bits())
            }),
        );
        self.register("atof", self.handlers["strtod"].clone());
        self.register(
            "__sincosf_stret",
            stub_handler(|a, _, _| {
                let (s, c) = f32::from_bits(a.fp[0] as u32).sin_cos();
                StubOutcome::ReturnRect([s.to_bits() as u64, c.to_bits() as u64, 0, 0])
            }),
        );
        self.register("__exp10f",stub_handler(|a,_,_|StubOutcome::ReturnFloat(10f32.powf(f32::from_bits(a.fp[0]as u32)).to_bits()as u64)));
        for name in ["__tolower", "__toupper", "tolower", "toupper"] {
            self.register(
                name,
                stub_handler(move |a, _, _| {
                    let c = a.args[0] as u32;
                    let output = if c > 127 {
                        c
                    } else if name.ends_with("lower") {
                        (c as u8).to_ascii_lowercase() as u32
                    } else {
                        (c as u8).to_ascii_uppercase() as u32
                    };
                    StubOutcome::Return(output as u64)
                }),
            );
        }
        // Darwin scalar math calls pass their values in s0/s1 or d0/d1.
        for symbol in [
            "sinf", "cosf", "acosf", "tanf", "tanhf", "log10f", "logf", "powf", "fmodf", "sin",
            "cos", "pow", "log", "fmod", "exp", "exp2f", "expf", "atan2f", "atanf", "asinhf",
            "asinf",
        ] {
            self.register(
                symbol,
                stub_handler(move |a, _, _| {
                    macro_rules! evaluate {
                        ($op:expr,$x:expr,$y:expr) => {
                            match $op {
                                "exp" => $x.exp(),
                                "exp2" => $x.exp2(),
                                "atan2" => $x.atan2($y),
                                "atan" => $x.atan(),
                                "asinh" => $x.asinh(),
                                "asin" => $x.asin(),
                                "sin" => $x.sin(),
                                "cos" => $x.cos(),
                                "acos" => $x.acos(),
                                "tan" => $x.tan(),
                                "tanh" => $x.tanh(),
                                "log" => $x.ln(),
                                "log10" => $x.log10(),
                                "pow" => $x.powf($y),
                                "fmod" => $x % $y,
                                _ => unreachable!(),
                            }
                        };
                    }
                    let bits = if let Some(op) = symbol.strip_suffix('f') {
                        evaluate!(
                            op,
                            f32::from_bits(a.fp[0] as u32),
                            f32::from_bits(a.fp[1] as u32)
                        )
                        .to_bits() as u64
                    } else {
                        evaluate!(symbol, f64::from_bits(a.fp[0]), f64::from_bits(a.fp[1]))
                            .to_bits()
                    };
                    StubOutcome::ReturnFloat(bits)
                }),
            );
        }
        self.register(
            "fabs",
            stub_handler(|a: &StubArgs, _m, _o| {
                let v = f64::from_bits(a.fp[0]).abs();
                StubOutcome::ReturnFloat(v.to_bits())
            }),
        );
        self.register(
            "trunc",
            stub_handler(|a: &StubArgs, _m, _o| {
                let v = f64::from_bits(a.fp[0]).trunc();
                StubOutcome::ReturnFloat(v.to_bits())
            }),
        );
        // ---- Darwin os_log / stdio / dlopen / dyld stubs (hit by Xcode Debug launcher) ----
        self.register(
            "os_log_create",
            stub_handler(|a: &StubArgs, mem: &mut GuestMemory, _o| {
                let subsys = mem.read_cstring(a.args[0], 128).unwrap_or_default();
                let cat = mem.read_cstring(a.args[1], 128).unwrap_or_default();
                eprintln!("[wineglass:os_log] os_log_create({subsys:?}, {cat:?})");
                StubOutcome::Return(1)
            }),
        );
        self.register(
            "os_log_type_enabled",
            stub_handler(|_a: &StubArgs, _m, _o| StubOutcome::Return(0)),
        );
        self.register(
            "_os_log_impl",
            stub_handler(|_a: &StubArgs, _m, _o| StubOutcome::Return(0)),
        );
        self.register(
            "_os_log_error_impl",
            stub_handler(|_a: &StubArgs, _m, _o| StubOutcome::Return(0)),
        );
        self.register(
            "strchr",
            stub_handler(|a: &StubArgs, mem: &mut GuestMemory, _o| {
                let needle = a.args[1] as u8;
                let mut cur = a.args[0];
                for _ in 0..4096 {
                    let Ok(b) = mem.read_bytes(cur, 1) else {
                        break;
                    };
                    if b[0] == needle {
                        return StubOutcome::Return(cur);
                    }
                    if b[0] == 0 {
                        break;
                    }
                    cur += 1;
                }
                StubOutcome::Return(0)
            }),
        );
        self.register(
            "fwrite",
            stub_handler(|a: &StubArgs, mem: &mut GuestMemory, out: &mut Vec<u8>| {
                let (ptr, size, nmemb) = (a.args[0], a.args[1] as usize, a.args[2] as usize);
                let total = size.saturating_mul(nmemb).min(8192);
                if let Ok(bytes) = mem.read_bytes(ptr, total) {
                    out.extend_from_slice(&bytes);
                }
                StubOutcome::Return(nmemb as u64)
            }),
        );
        self.register(
            "freopen",
            stub_handler(|a: &StubArgs, _m, _o| StubOutcome::Return(a.args[2])),
        );
        self.register(
            "__stderrp",
            stub_handler(|_a: &StubArgs, _m, _o| StubOutcome::Return(0)),
        );
        self.register(
            "localtime",
            stub_handler(|_a: &StubArgs, _m, _o| StubOutcome::Return(0)),
        );
        self.register(
            "_dyld_image_count",
            stub_handler(|_a: &StubArgs, _m, _o| StubOutcome::Return(1)),
        );
        self.register(
            "_dyld_get_image_header",
            stub_handler(|_a: &StubArgs, _m, _o| StubOutcome::Return(0x1_0000_0000)),
        );
        self.register(
            "_dyld_get_image_name",
            stub_handler(|_a: &StubArgs, _m, _o| StubOutcome::Return(0)),
        );
        self.register(
            "_dyld_get_dlopen_image_header",
            stub_handler(|_a: &StubArgs, _m, _o| StubOutcome::Return(0)),
        );
        self.register(
            "getsectiondata",
            stub_handler(|_a: &StubArgs, _m, _o| StubOutcome::Return(0)),
        );
        self.register(
            "dlopen",
            stub_handler(|a: &StubArgs, mem: &mut GuestMemory, _o| {
                let path = mem.read_cstring(a.args[0], 512).unwrap_or_default();
                eprintln!("[wineglass:dlopen] dlopen({path:?}) -> not yet loaded (dynamic dylib chaining pending)");
                StubOutcome::Return(0)
            }),
        );
        self.register(
            "dlsym",
            stub_handler(|a: &StubArgs, mem: &mut GuestMemory, _o| {
                let sym = mem.read_cstring(a.args[1], 256).unwrap_or_default();
                eprintln!("[wineglass:dlsym] dlsym({sym:?}) -> NULL");
                StubOutcome::Return(0)
            }),
        );
        self.register(
            "dlerror",
            stub_handler(|_a: &StubArgs, _m, _o| StubOutcome::Return(0)),
        );
        // ---- heap stubs (shared bump + free-list allocator) ----
        let heap = std::sync::Arc::new(std::sync::Mutex::new(HeapState::new()));
        libcxx::install(self, heap.clone());
        for symbol in ["malloc", "_Znwm", "_Znam"] {
            let h = heap.clone();
            self.register(
                symbol,
                stub_handler(move |a: &StubArgs, _m, _o| {
                    let mut g = h.lock().unwrap();
                    let p = g.alloc(a.args[0]);
                    eprintln!(
                        "[wineglass:stub] malloc({}) -> 0x{p:x} call_site=0x{:x}",
                        a.args[0], a.call_site
                    );
                    StubOutcome::Return(p)
                }),
            );
        }
        {
            let h = heap.clone();
            self.register(
                "calloc",
                stub_handler(move |a: &StubArgs, mem: &mut GuestMemory, _o| {
                    let total = a.args[0].saturating_mul(a.args[1]);
                    let mut g = h.lock().unwrap();
                    let p = g.alloc(total);
                    drop(g);
                    if p != 0 {
                        let _ = mem.write_bytes(p, &vec![0u8; total as usize]);
                    }
                    eprintln!(
                        "[wineglass:stub] calloc({}, {}) -> 0x{p:x} call_site=0x{:x}",
                        a.args[0], a.args[1], a.call_site
                    );
                    StubOutcome::Return(p)
                }),
            );
        }
        {
            let h = heap.clone();
            self.register("realloc", stub_handler(move |a: &StubArgs, mem: &mut GuestMemory, _o| {
                let (ptr, new_size) = (a.args[0], a.args[1]);
                let old_size = {
                    let g = h.lock().unwrap();
                    g.live.get(&ptr).copied().unwrap_or(0)
                };
                if ptr == 0 {
                    let mut g = h.lock().unwrap();
                    return StubOutcome::Return(g.alloc(new_size));
                }
                if new_size == 0 {
                    let mut g = h.lock().unwrap();
                    g.free(ptr);
                    return StubOutcome::Return(0);
                }
                let new_ptr = {
                    let mut g = h.lock().unwrap();
                    g.alloc(new_size)
                };
                if new_ptr != 0 && old_size > 0 {
                    let n = old_size.min(new_size) as usize;
                    if let Ok(data) = mem.read_bytes(ptr, n) {
                        let _ = mem.write_bytes(new_ptr, &data);
                    }
                }
                let mut g = h.lock().unwrap();
                g.free(ptr);
                eprintln!("[wineglass:stub] realloc(0x{ptr:x}, {new_size}) -> 0x{new_ptr:x} call_site=0x{:x}", a.call_site);
                StubOutcome::Return(new_ptr)
            }));
        }
        for symbol in ["free", "_ZdlPv", "_ZdaPv"] {
            let h = heap.clone();
            self.register(
                symbol,
                stub_handler(move |a: &StubArgs, _m, _o| {
                    if a.args[0] != 0 {
                        let mut g = h.lock().unwrap();
                        g.free(a.args[0]);
                    }
                    StubOutcome::Return(0)
                }),
            );
        }
        self.register(
            "abort",
            stub_handler(|a: &StubArgs, _, _| {
                eprintln!("[wineglass:stub] abort() call_site=0x{:x}", a.call_site);
                StubOutcome::Exit(134)
            }),
        );
        self.register("getenv", stub_handler(|a: &StubArgs, mem: &mut GuestMemory, _o| {
            let name = mem.read_cstring(a.args[0], 256).unwrap_or_default();
            eprintln!("[wineglass:stub] getenv({name:?}) -> NULL (phase 2: no guest env mediation yet) call_site=0x{:x}", a.call_site);
            StubOutcome::Return(0)
        }));
        // ---- Real host time (no fixed epoch!) ----
        self.register(
            "time",
            stub_handler(|a: &StubArgs, mem: &mut GuestMemory, _o| {
                let secs = wineglass_host::unix_time().secs as u64;
                if a.args[0] != 0 {
                    let _ = mem.write_u64(a.args[0], secs);
                }
                StubOutcome::Return(secs)
            }),
        );
        self.register(
            "clock",
            stub_handler(|_, _, _| {
                // Darwin CLOCKS_PER_SEC = 1_000_000 (microseconds)
                let us = wineglass_host::monotonic_nanos() / 1_000;
                StubOutcome::Return(us)
            }),
        );
        self.register(
            "gettimeofday",
            stub_handler(|a: &StubArgs, mem: &mut GuestMemory, _o| {
                let tv = a.args[0];
                let t = wineglass_host::unix_time();
                if tv != 0 {
                    let _ = mem.write_u64(tv, t.secs as u64);
                    let _ = mem.write_u64(tv + 8, (t.nanos / 1_000) as u64);
                }
                let tz = a.args[1];
                if tz != 0 {
                    let lt = wineglass_host::local_time();
                    let _ = mem.write_u32(tz, (-lt.utc_offset_secs / 60) as u32);
                    let _ = mem.write_u32(tz + 4, 0);
                }
                StubOutcome::Return(0)
            }),
        );
        self.register(
            "clock_gettime_nsec_np",
            stub_handler(|a, _, _| {
                StubOutcome::Return(if a.args[0] == 0 {
                    let t = wineglass_host::unix_time();
                    (t.secs as u64) * 1_000_000_000 + t.nanos as u64
                } else {
                    wineglass_host::monotonic_nanos()
                })
            }),
        );
        self.register(
            "clock_gettime",
            stub_handler(|a: &StubArgs, mem: &mut GuestMemory, _o| {
                let clk_id = a.args[0];
                let tp = a.args[1];
                if tp == 0 {
                    return StubOutcome::Return(u64::MAX);
                }
                // Darwin: CLOCK_REALTIME = 0, CLOCK_MONOTONIC = 6
                let (secs, nanos) = if clk_id == 6 || clk_id == 4 {
                    let ns = wineglass_host::monotonic_nanos();
                    (ns / 1_000_000_000, (ns % 1_000_000_000) as u64)
                } else {
                    let t = wineglass_host::unix_time();
                    (t.secs as u64, t.nanos as u64)
                };
                let _ = mem.write_u64(tp, secs);
                let _ = mem.write_u64(tp + 8, nanos);
                StubOutcome::Return(0)
            }),
        );
        self.register(
            "mach_absolute_time",
            stub_handler(|_, _, _| StubOutcome::Return(wineglass_host::monotonic_nanos())),
        );
        self.register(
            "mach_timebase_info",
            stub_handler(|a: &StubArgs, mem: &mut GuestMemory, _o| {
                if a.args[0] != 0 {
                    let _ = mem.write_u32(a.args[0], 1); // numer = 1
                    let _ = mem.write_u32(a.args[0] + 4, 1); // denom = 1 (nanoseconds)
                }
                StubOutcome::Return(0)
            }),
        );
        // ---- Mediated BSD socket stubs (default-deny local/private) ----
        let sockets = std::sync::Arc::new(std::sync::Mutex::new(wineglass_host::SocketTable::new(
            wineglass_host::NetworkPolicy::default(),
        )));
        {
            let st = sockets.clone();
            self.register(
                "socket",
                stub_handler(move |_a: &StubArgs, _m, _o| {
                    let fd = st.lock().unwrap().socket();
                    StubOutcome::Return(fd as u64)
                }),
            );
        }
        {
            let st = sockets.clone();
            self.register(
                "connect",
                stub_handler(move |a: &StubArgs, mem: &mut GuestMemory, _o| {
                    let fd = a.args[0] as i32;
                    let sa = a.args[1];
                    let Ok(bytes) = mem.read_bytes(sa, 16) else {
                        return StubOutcome::Return(u64::MAX);
                    };
                    // Darwin sockaddr_in: len(u8), family(u8), port(u16 BE), addr(4 bytes)
                    if bytes[1] != 2 {
                        return StubOutcome::Return(u64::MAX);
                    }
                    let port = u16::from_be_bytes([bytes[2], bytes[3]]);
                    let host = format!("{}.{}.{}.{}", bytes[4], bytes[5], bytes[6], bytes[7]);
                    match st.lock().unwrap().connect_host(fd, &host, port) {
                        Ok(()) => StubOutcome::Return(0),
                        Err(e) => {
                            eprintln!("[wineglass:net] connect({host}:{port}) denied/failed: {e}");
                            StubOutcome::Return(u64::MAX)
                        }
                    }
                }),
            );
        }
        {
            let st = sockets.clone();
            self.register(
                "send",
                stub_handler(move |a: &StubArgs, mem: &mut GuestMemory, _o| {
                    let (fd, buf, len) = (a.args[0] as i32, a.args[1], a.args[2] as usize);
                    let Ok(data) = mem.read_bytes(buf, len) else {
                        return StubOutcome::Return(u64::MAX);
                    };
                    match st.lock().unwrap().send(fd, &data) {
                        Ok(n) => StubOutcome::Return(n as u64),
                        Err(_) => StubOutcome::Return(u64::MAX),
                    }
                }),
            );
        }
        {
            let st = sockets.clone();
            self.register(
                "recv",
                stub_handler(move |a: &StubArgs, mem: &mut GuestMemory, _o| {
                    let (fd, buf_ptr, len) = (a.args[0] as i32, a.args[1], a.args[2] as usize);
                    let mut tmp = vec![0u8; len.min(65536)];
                    match st.lock().unwrap().recv(fd, &mut tmp) {
                        Ok(n) => {
                            let _ = mem.write_bytes(buf_ptr, &tmp[..n]);
                            StubOutcome::Return(n as u64)
                        }
                        Err(_) => StubOutcome::Return(u64::MAX),
                    }
                }),
            );
        }
        {
            let st = sockets;
            self.register(
                "close",
                stub_handler(move |a: &StubArgs, _m, _o| {
                    let fd = a.args[0] as i32;
                    StubOutcome::Return(st.lock().unwrap().close(fd) as i64 as u64)
                }),
            );
        }
        self.register("setsockopt", stub_handler(|_, _, _| StubOutcome::Return(0)));
        self.register("getsockopt", stub_handler(|_, _, _| StubOutcome::Return(0)));
        self.register(
            "getaddrinfo",
            stub_handler(|_, _, _| {
                // EAI_FAIL (-1) placeholder until full addrinfo heap struct emission
                StubOutcome::Return((-1i64) as u64)
            }),
        );
    }
}

/// Guest heap region (mapped by the loader; handlers only hand out pointers).
pub const HEAP_BASE: u64 = 0x3000_0000;
pub const HEAP_SIZE: u64 = 0x100_0000; // 16 MiB

pub struct HeapState {
    bump: u64,
    freed: Vec<(u64, u64)>,
    live: std::collections::HashMap<u64, u64>,
}
impl HeapState {
    pub fn new() -> Self {
        Self {
            // Keep general allocations clear of framework metadata and objects.
            bump: HEAP_BASE + 0x10_0000,
            freed: Vec::new(),
            live: std::collections::HashMap::new(),
        }
    }
    fn round16(n: u64) -> u64 {
        ((n.max(1)) + 15) & !15u64
    }
    pub fn alloc(&mut self, size: u64) -> u64 {
        if size > HEAP_SIZE {
            return 0;
        }
        let want = Self::round16(size);
        if let Some(pos) = self.freed.iter().position(|(_, sz)| *sz >= want) {
            let (ptr, sz) = self.freed.remove(pos);
            if sz > want + 16 {
                self.freed.push((ptr + want, sz - want));
            }
            self.live.insert(ptr, size);
            return ptr;
        }
        let ptr = self.bump;
        if ptr
            .checked_add(want)
            .map_or(true, |end| end > HEAP_BASE + HEAP_SIZE - 0x3000)
        {
            return 0;
        }
        self.bump += want;
        self.live.insert(ptr, size);
        ptr
    }
    pub fn free(&mut self, ptr: u64) {
        if let Some(sz) = self.live.remove(&ptr) {
            self.freed.push((ptr, Self::round16(sz)));
        }
    }
}
impl Default for HeapState {
    fn default() -> Self {
        Self::new()
    }
}

fn guest_strlen(mem: &GuestMemory, ptr: u64) -> Option<u64> {
    let mut n: u64 = 0;
    loop {
        if n > 1_000_000 {
            return None;
        }
        let b = mem.read_bytes(ptr + n, 1).ok()?[0];
        if b == 0 {
            return Some(n);
        }
        n += 1;
    }
}
fn guest_strcmp(mem: &GuestMemory, mut p: u64, mut q: u64) -> i64 {
    loop {
        let a = mem.read_bytes(p, 1).map(|v| v[0]).unwrap_or(0);
        let b = mem.read_bytes(q, 1).map(|v| v[0]).unwrap_or(0);
        if a != b {
            return a as i64 - b as i64;
        }
        if a == 0 {
            return 0;
        }
        p += 1;
        q += 1;
    }
}
fn guest_strncmp(mem: &GuestMemory, mut p: u64, mut q: u64, n: u64) -> i64 {
    for _ in 0..n {
        let a = mem.read_bytes(p, 1).map(|v| v[0]).unwrap_or(0);
        let b = mem.read_bytes(q, 1).map(|v| v[0]).unwrap_or(0);
        if a != b {
            return a as i64 - b as i64;
        }
        if a == 0 {
            return 0;
        }
        p += 1;
        q += 1;
    }
    0
}

/// Darwin AArch64 variadic argument: slots on the guest stack at [sp + idx*8].
/// Falls back to the register file for synthetic (non-guest) callers.
fn stack_variadic_arg(a: &StubArgs, mem: &GuestMemory, idx: usize) -> u64 {
    if a.sp != 0 {
        if let Ok(v) = mem.read_u64(a.sp.wrapping_add((idx as u64) * 8)) {
            return v;
        }
    }
    a.args.get(idx + 1).copied().unwrap_or(0)
}

/// Minimal C-format expansion shared by printf/snprintf.
/// `next_arg` yields successive variadic argument values (raw 64-bit slots).
fn format_guest(
    fmt: &str,
    mem: &GuestMemory,
    next_arg: &mut dyn FnMut(&GuestMemory) -> u64,
) -> String {
    let mut out = String::new();
    let mut chars = fmt.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        // flags
        while matches!(chars.peek(), Some('-' | '+' | ' ' | '#' | '0')) {
            chars.next();
        }
        // width (digits or *)
        if chars.peek() == Some(&'*') {
            chars.next();
            let _ = next_arg(mem);
        } else {
            while matches!(chars.peek(), Some(d) if d.is_ascii_digit()) {
                chars.next();
            }
        }
        // precision
        let mut precision: Option<usize> = None;
        if chars.peek() == Some(&'.') {
            chars.next();
            let mut p = String::new();
            while matches!(chars.peek(), Some(d) if d.is_ascii_digit()) {
                p.push(chars.next().unwrap());
            }
            precision = p.parse().ok();
        }
        // length modifiers
        let mut long: u32 = 0;
        loop {
            match chars.peek() {
                Some('l') => {
                    chars.next();
                    long += 1;
                }
                Some('h') | Some('z') | Some('j') | Some('t') | Some('q') => {
                    chars.next();
                }
                _ => break,
            }
        }
        let Some(spec) = chars.next() else {
            out.push('%');
            break;
        };
        let raw = next_arg(mem);
        match spec {
            '%' => out.push('%'),
            's' => out.push_str(&mem.read_cstring(raw, 8192).unwrap_or_default()),
            'c' => out.push((raw as u8) as char),
            'd' | 'i' => {
                let v: i64 = if long > 0 {
                    raw as i64
                } else {
                    (raw as u32 as i32) as i64
                };
                out.push_str(&format!("{v}"));
            }
            'u' => {
                let v: u64 = if long > 0 { raw } else { (raw as u32) as u64 };
                out.push_str(&format!("{v}"));
            }
            'x' => out.push_str(&format!(
                "{:x}",
                if long > 0 { raw } else { (raw as u32) as u64 }
            )),
            'X' => out.push_str(&format!(
                "{:X}",
                if long > 0 { raw } else { (raw as u32) as u64 }
            )),
            'p' => out.push_str(&format!("0x{raw:x}")),
            'f' | 'F' | 'e' | 'E' | 'g' | 'G' => {
                let d = f64::from_bits(raw);
                let p = precision.unwrap_or(6);
                match spec {
                    'e' | 'E' => out.push_str(&format!("{d:.p$e}")),
                    'g' | 'G' => out.push_str(&format!("{d}")),
                    _ => out.push_str(&format!("{d:.p$}")),
                }
            }
            other => {
                out.push('%');
                out.push(other);
            }
        }
    }
    out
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
                0,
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
    fn string_and_heap_stubs() {
        let mut reg = StubRegistry::with_builtins();
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x2000);
        mem.map_region(crate::stubs::HEAP_BASE, crate::stubs::HEAP_SIZE);
        mem.write_bytes(0x1000, b"hello\0").unwrap();
        let out = reg
            .dispatch("strlen", [0x1000, 0, 0, 0, 0, 0, 0, 0], 0, 0, 0, &mut mem)
            .unwrap();
        assert_eq!(out, StubOutcome::Return(5));
        // malloc -> memcpy -> strcmp roundtrip through the guest heap
        let p = reg
            .dispatch("malloc", [32, 0, 0, 0, 0, 0, 0, 0], 0, 0, 0, &mut mem)
            .unwrap();
        let StubOutcome::Return(ptr) = p else {
            panic!("malloc")
        };
        assert!(ptr >= crate::stubs::HEAP_BASE);
        reg.dispatch("memcpy", [ptr, 0x1000, 6, 0, 0, 0, 0, 0], 0, 0, 0, &mut mem)
            .unwrap();
        let cmp = reg
            .dispatch("strcmp", [ptr, 0x1000, 0, 0, 0, 0, 0, 0], 0, 0, 0, &mut mem)
            .unwrap();
        assert_eq!(cmp, StubOutcome::Return(0));
        reg.dispatch("free", [ptr, 0, 0, 0, 0, 0, 0, 0], 0, 0, 0, &mut mem)
            .unwrap();
    }

    #[test]
    fn printf_reads_darwin_stack_variadics() {
        let mut reg = StubRegistry::with_builtins();
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x2000);
        mem.map_region(0x8000, 0x1000); // fake stack at 0x8000
        mem.write_bytes(0x1000, b"n=%d s=%s\n\0").unwrap();
        mem.write_bytes(0x1100, b"stack\0").unwrap();
        // x0 = fmt, variadics on stack: [sp]=42, [sp+8]="stack"
        mem.write_u64(0x8000, 42).unwrap();
        mem.write_u64(0x8008, 0x1100).unwrap();
        reg.dispatch(
            "printf",
            [0x1000, 0, 0, 0, 0, 0, 0, 0],
            0,
            0,
            0x8000,
            &mut mem,
        )
        .unwrap();
        assert_eq!(String::from_utf8_lossy(&reg.stdout), "n=42 s=stack\n");
    }

    #[test]
    fn exit_stub_requests_exit() {
        let mut reg = StubRegistry::with_builtins();
        let mut mem = GuestMemory::new();
        let out = reg
            .dispatch("exit", [7, 0, 0, 0, 0, 0, 0, 0], 0, 0, 0, &mut mem)
            .unwrap();
        assert_eq!(out, StubOutcome::Exit(7));
    }
}
