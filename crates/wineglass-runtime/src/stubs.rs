mod clock_extras;
mod error_strings;
mod extra_strings;
mod guest_addrinfo;
#[cfg(test)]
mod guest_addrinfo_tests;
mod guest_callback;
mod guest_network_trace;
mod guest_tcp;
mod guest_wait;
mod strdup;
mod unwind;
pub use guest_callback::{GuestCallback, GuestCallbackResult, GuestCallbackReturn};
pub use guest_tcp::{install_guest_tcp, GuestTcp};
pub use guest_wait::GuestWait;
pub(crate) use guest_wait::GuestWaitResult;
mod guest_crc32;
mod guest_deflate;
mod guest_zlib;
mod libcxx;
mod libcxx_threads;
mod log_buffer;
mod strto_int;
pub use log_buffer::{LogSnapshot, StubLog};
mod inet;
mod net_extra;
mod os_dlopen_refusal;
mod os_getenv_setenv;
mod os_mach_timebase_info;
mod os_msync;
pub(crate) mod os_pthread_getspecific;
mod procinfo;
pub(crate) mod pthread_attrs;
mod scanf;
mod stdio_extra;
use crate::memory::GuestMemory;
use std::collections::HashMap;

// Use the host's established C math library rather than computing 2^n first:
// a separately overflowed or underflowed power gives incorrect ldexp results.
#[cfg_attr(all(unix, not(target_vendor = "apple")), link(name = "m"))]
#[cfg_attr(all(windows, target_env = "msvc"), link(name = "ucrt"))]
extern "C" {
    #[link_name = "ldexp"]
    fn host_ldexp(value: f64, exponent: i32) -> f64;
    // On the supported IEEE binary-float hosts scalbnf and ldexpf are
    // equivalent; the Windows UCRT exports scalbnf but not ldexpf.
    #[link_name = "scalbnf"]
    fn host_ldexpf(value: f32, exponent: i32) -> f32;
    #[link_name = "frexp"]
    fn host_frexp(value: f64, exponent: *mut i32) -> f64;
}

#[derive(Debug, Clone)]
pub struct StubArgs<'a> {
    pub name: &'a str,
    pub args: [u64; 8],
    /// Scalar FP/SIMD argument registers d0..d7 (raw 64-bit bits).
    pub fp: [u64; 8],
    /// Return address (x30) at stub entry — the call site.
    pub call_site: u64,
    pub guest_pc: u64,
    /// Whether this import is running on the guest main CPU context.
    pub on_main_thread: bool,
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
    Pthread,
    CxxThreadKey,
    JumpBuffer(bool),
    TlvBootstrap,
    TlvAtExit,
    ErrnoAddress,
    ReturnWithErrno {
        value: u64,
        errno: u32,
    },
    Return(u64),
    ReturnFloat(u64),
    ReturnFloatWithErrno {
        bits: u64,
        errno: u32,
    },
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
    /// Call guest code, resume native logic, then return to the original caller.
    GuestCallback(GuestCallback),
    GuestWait(GuestWait),
    Exit(i64),
}

pub type StubHandler = std::sync::Arc<
    std::sync::Mutex<
        dyn FnMut(&StubArgs<'_>, &mut GuestMemory, &mut Vec<u8>) -> StubOutcome + Send,
    >,
>;

/// Wrap a closure as a shareable stub handler.
pub fn stub_handler<F>(f: F) -> StubHandler
where
    F: FnMut(&StubArgs<'_>, &mut GuestMemory, &mut Vec<u8>) -> StubOutcome + Send + 'static,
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
    data_words: HashMap<String, u32>,
    pub(crate) on_main_thread: bool,
    worker_call_trace_enabled: bool,
    thread_startup_trace_remaining: u8,
    guest_network_trace: guest_network_trace::Trace,
    pub log: StubLog,
    pub stdout: Vec<u8>,
    addr_names: std::sync::Arc<HashMap<u64, String>>,
}

// A task name in the isolated guest Mach namespace, not a host process handle.
pub(crate) const MACH_TASK_SELF_PORT: u32 = 0x103;

impl Default for StubRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl StubRegistry {
    pub fn new() -> Self {
        Self {
            handlers: HashMap::new(),
            data_words: HashMap::new(),
            on_main_thread: true,
            worker_call_trace_enabled: std::env::var_os("WINEGLASS_WORKER_CALL_TRACE")
                .is_some_and(|value| value == "1"),
            thread_startup_trace_remaining: if std::env::var_os("WINEGLASS_TRACE_THREAD_STARTUP")
                .is_some_and(|value| value == "1")
            {
                128
            } else {
                0
            },
            guest_network_trace: guest_network_trace::Trace::from_env(),
            log: StubLog::default(),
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

    /// Initial guest value of a registered 32-bit imported data symbol.
    pub fn register_data_word_u32(&mut self, name: &str, value: u32) {
        self.data_words.insert(name.to_string(), value);
    }

    pub fn data_word_u32(&self, name: &str) -> Option<u32> {
        self.data_words
            .get(name)
            .or_else(|| {
                name.strip_prefix('_')
                    .and_then(|bare| self.data_words.get(bare))
            })
            .copied()
    }

    pub fn has_handler(&self, name: &str) -> bool {
        Self::get_handler(&self.handlers, name).is_some()
    }

    /// Clone a registered import handler for a compatibility layer that needs
    /// to wrap an existing scoped service (e.g. bundle descriptors and sockets).
    pub fn registered_handler(&self, name: &str) -> Option<StubHandler> {
        Self::get_handler(&self.handlers, name).cloned()
    }
    fn get_handler<'a>(
        handlers: &'a HashMap<String, StubHandler>,
        name: &str,
    ) -> Option<&'a StubHandler> {
        if let Some(h) = handlers.get(name) {
            return Some(h);
        }
        match name.strip_prefix('_') {
            Some(bare) => handlers.get(bare),
            None => {
                let mut buf = [0u8; 128];
                let n = name.len() + 1;
                if n <= buf.len() {
                    buf[0] = b'_';
                    buf[1..n].copy_from_slice(name.as_bytes());
                    // Valid UTF-8: '_' followed by a valid &str.
                    handlers.get(std::str::from_utf8(&buf[..n]).unwrap_or(""))
                } else {
                    handlers.get(&format!("_{name}"))
                }
            }
        }
    }

    pub(crate) fn thread_startup_trace_enabled(&self) -> bool {
        self.thread_startup_trace_remaining != 0
    }

    pub(crate) fn trace_thread_startup(&mut self, op: &str, status: Option<u64>) {
        if self.thread_startup_trace_remaining == 0 {
            return;
        }
        self.thread_startup_trace_remaining -= 1;
        if let Some(status) = status {
            eprintln!("[wineglass:thread-startup] {op} status={status}");
        } else {
            eprintln!("[wineglass:thread-startup] {op} parked");
        }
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
        self.log.record(name, args, call_site);
        let handler = Self::get_handler(&self.handlers, name);
        first_call_trace(name, handler.is_some());
        if self.worker_call_trace_enabled && !self.on_main_thread {
            worker_call_trace(name, args, call_site, handler.is_some());
        }
        let handler = handler?;
        let stub_args = StubArgs {
            name,
            on_main_thread: self.on_main_thread,
            args,
            fp,
            call_site,
            guest_pc,
            sp,
            all_regs,
            addr_names: self.addr_names.clone(),
        };
        let mut outcome = handler.lock().unwrap()(&stub_args, memory, &mut self.stdout);
        self.guest_network_trace
            .observe(name, self.on_main_thread, &mut outcome);
        if self.thread_startup_trace_enabled() {
            let op = name.trim_start_matches('_');
            if op.starts_with("pthread_attr_") {
                if let StubOutcome::Return(status) = outcome {
                    self.trace_thread_startup(op, Some(status));
                }
            }
        }
        Some(outcome)
    }

    /// Set once before guest execution. New registries install an offline resolver.
    pub fn install_guest_addrinfo(
        &mut self,
        resolver: wineglass_host::net::bounded_dns::BoundedDns,
    ) {
        self.install_guest_addrinfo_with_observer(resolver, |_, _| {});
    }

    /// The observer receives only a named TCP endpoint with a nonzero port that
    /// was successfully published to the guest. The name is the exact input,
    /// not a claim about a canonical DNS name. This is not a connection gate.
    pub fn install_guest_addrinfo_with_observer(
        &mut self,
        resolver: wineglass_host::net::bounded_dns::BoundedDns,
        on_publish: impl Fn(&str, std::net::SocketAddr) + Send + Sync + 'static,
    ) {
        guest_addrinfo::install(
            self,
            move |name, port| resolver.resolve(name, port),
            on_publish,
        );
    }

    pub fn install_builtins(&mut self) {
        // Read once per registry; hot libc paths only branch on the captured flag.
        let verbose_runtime_trace =
            std::env::var_os("WINEGLASS_VERBOSE_RUNTIME_TRACE").is_some_and(|value| value == "1");
        self.data_words
            .insert("mach_task_self_".into(), MACH_TASK_SELF_PORT);
        scanf::install(self);
        stdio_extra::install(self);
        inet::install(self);
        net_extra::install(self);
        net_extra::ca_bundle::install_stat(self);
        procinfo::install(self);

        // msync(addr, len, flags). Darwin's flag word, not Linux's (MS_SYNC is
        // 0x10) and Darwin's validation order, both from os_msync. Guest mappings
        // are anonymous RAM, so a validated call has nothing to write back.
        self.register(
            "msync",
            stub_handler(|a: &StubArgs, mem: &mut GuestMemory, _o| {
                let (addr, len, flags) = (a.args[0], a.args[1], a.args[2] as i32);
                match os_msync::plan(addr, len, flags, |start, span| mem.is_mapped(start, span)) {
                    Ok(op) => {
                        eprintln!("{}", op.log_line(addr, len));
                        StubOutcome::Return(0)
                    }
                    Err(reason) => {
                        eprintln!("{}", reason.log_line(addr, len));
                        StubOutcome::ReturnWithErrno {
                            value: (-1i64) as u64,
                            errno: reason.errno() as u32,
                        }
                    }
                }
            }),
        );
        // The current runtime has one guest thread. Each registry gets its own continuation.
        let mut strtok_next = None::<u64>;
        self.register(
            "strtok",
            stub_handler(move |a, mem, _| {
                let input = if a.args[0] != 0 {
                    Some(a.args[0])
                } else {
                    strtok_next.take()
                };
                // A new string always replaces the previous sequence, including empty input.
                strtok_next = None;
                let Some(input) = input else {
                    return StubOutcome::Return(0);
                };
                let delim_ptr = a.args[1];
                if delim_ptr == 0 {
                    return StubOutcome::Return(0);
                }

                let result = (|| {
                    let read = |mem: &GuestMemory, base: u64, i: u64| {
                        let ptr = base.checked_add(i)?;
                        Some((ptr, mem.read_bytes(ptr, 1).ok()?[0]))
                    };
                    let mut delimiters = [false; 256];
                    let mut terminated = false;
                    for i in 0..4096 {
                        let (_, b) = read(mem, delim_ptr, i)?;
                        if b == 0 {
                            terminated = true;
                            break;
                        }
                        delimiters[usize::from(b)] = true;
                    }
                    if !terminated {
                        return None;
                    }

                    let mut start = None;
                    for i in 0..262_144 {
                        let (ptr, b) = read(mem, input, i)?;
                        if b == 0 {
                            return start;
                        }
                        if delimiters[usize::from(b)] {
                            if start.is_some() {
                                let next = ptr.checked_add(1)?;
                                mem.write_bytes(ptr, &[0]).ok()?;
                                strtok_next = Some(next);
                                return start;
                            }
                        } else if start.is_none() {
                            start = Some(ptr);
                        }
                    }
                    None
                })();
                StubOutcome::Return(result.unwrap_or(0))
            }),
        );

        // Darwin lconv in the C locale. The ten string fields have static
        // lifetime, and unspecified monetary values use CHAR_MAX.
        let mut locale = None;
        self.register(
            "localeconv",
            stub_handler(move |_, mem, _| {
                if locale.is_none() {
                    if let Some(base) = mem.allocate_scratch(112) {
                        let mut data = [0u8; 112];
                        for i in 0..10 {
                            let ptr = base + if i == 0 { 96 } else { 97 };
                            data[8 * i..8 * i + 8].copy_from_slice(&ptr.to_le_bytes());
                        }
                        data[80..94].fill(127);
                        data[96] = b'.';
                        if mem.write_bytes(base, &data).is_ok() {
                            locale = Some(base);
                        }
                    }
                }
                StubOutcome::Return(locale.unwrap_or(0))
            }),
        );
        self.register("qsort", stub_handler(|_, _, _| StubOutcome::Sort));
        for name in ["setjmp", "longjmp"] {
            self.register(
                name,
                stub_handler(move |_, _, _| StubOutcome::JumpBuffer(name == "longjmp")),
            );
        }
        self.register(
            "_tlv_bootstrap",
            stub_handler(|_, _, _| StubOutcome::TlvBootstrap),
        );
        self.register(
            "_tlv_atexit",
            stub_handler(|_, _, _| StubOutcome::TlvAtExit),
        );
        self.register("__error", stub_handler(|_, _, _| StubOutcome::ErrnoAddress));
        self.register(
            "pthread_mutexattr_init",
            stub_handler(|a, mem, _| {
                StubOutcome::Return(if a.args[0] != 0 && mem.write_u32(a.args[0], 0).is_ok() {
                    0
                } else {
                    22
                })
            }),
        );
        self.register(
            "pthread_mutexattr_settype",
            stub_handler(|a, mem, _| {
                StubOutcome::Return(
                    if a.args[0] != 0
                        && a.args[1] <= 3
                        && mem.write_u32(a.args[0], a.args[1] as u32).is_ok()
                    {
                        0
                    } else {
                        22
                    },
                )
            }),
        );
        // Synchronization and lifecycle run on Machine, which owns both
        // the worker CPU contexts and shared guest memory.
        for name in [
            "semaphore_create",
            "semaphore_destroy",
            "semaphore_signal",
            "semaphore_wait",
            "usleep",
            "pthread_create",
            "pthread_join",
            "pthread_detach",
            "pthread_self",
            "pthread_threadid_np",
            "pthread_setname_np",
            "pthread_key_create",
            "pthread_key_delete",
            "pthread_getspecific",
            "pthread_setspecific",
            "pthread_cond_init",
            "pthread_cond_destroy",
            "pthread_cond_wait",
            "pthread_cond_signal",
            "pthread_cond_broadcast",
            "pthread_mutex_init",
            "pthread_mutex_destroy",
            "pthread_mutex_lock",
            "pthread_mutex_trylock",
            "pthread_mutex_unlock",
        ] {
            self.register(name, stub_handler(|_, _, _| StubOutcome::Pthread));
        }
        self.register(
            "pthread_equal",
            stub_handler(|a, _, _| StubOutcome::Return(u64::from(a.args[0] == a.args[1]))),
        );
        self.register(
            "pthread_mutexattr_destroy",
            stub_handler(|a, mem, _| {
                StubOutcome::Return(
                    if a.args[0] != 0 && mem.write_u32(a.args[0], u32::MAX).is_ok() {
                        0
                    } else {
                        22
                    },
                )
            }),
        );
        pthread_attrs::install(self);
        error_strings::install(self);
        clock_extras::install(self);
        guest_crc32::install(self);
        guest_deflate::install(self);
        guest_zlib::install(self);
        extra_strings::install(self);
        strto_int::install(self);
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
                        if verbose_runtime_trace {
                            eprintln!(
                                "[wineglass:stub] snprintf -> {text:?} call_site=0x{:x}",
                                a.call_site
                            );
                        }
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
                let _ = mem.move_bytes(dst, src, n);
                StubOutcome::Return(dst)
            }),
        );
        self.register(
            "memmove",
            stub_handler(|a: &StubArgs, mem: &mut GuestMemory, _o| {
                let (dst, src, n) = (a.args[0], a.args[1], a.args[2] as usize);
                let _ = mem.move_bytes(dst, src, n);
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
                match mem.compare_bytes(a.args[0], a.args[1], a.args[2]) {
                    Ok(value) => StubOutcome::Return(i64::from(value) as u64),
                    Err(_) => StubOutcome::ReturnWithErrno {
                        value: u64::MAX,
                        errno: 14,
                    },
                }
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
        for name in ["strtod", "atof"] {
            self.register(
                name,
                stub_handler(move |a, mem, _| {
                    let s = mem.read_cstring(a.args[0], 4096).unwrap_or_default();
                    let text = s.trim_start_matches(|c: char| c.is_ascii_whitespace());
                    let (v, consumed) = (1..=text.len().min(256))
                        .rev()
                        .find_map(|n| {
                            let v = text.get(..n)?.parse::<f64>().ok()?;
                            Some((v, s.len() - text.len() + n))
                        })
                        .unwrap_or((0.0, 0));
                    if name == "strtod" && a.args[1] != 0 {
                        let _ = mem.write_u64(a.args[1], a.args[0].wrapping_add(consumed as u64));
                    }
                    StubOutcome::ReturnFloat(v.to_bits())
                }),
            );
        }
        // Darwin's two-double homogenous aggregate returns in d0 and d1.
        self.register(
            "__sincos_stret",
            stub_handler(|a, _, _| {
                let (s, c) = f64::from_bits(a.fp[0]).sin_cos();
                StubOutcome::ReturnRect([s.to_bits(), c.to_bits(), 0, 0])
            }),
        );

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
        // Darwin assigns FP and integer argument registers independently:
        // ldexp takes d0 (s0 for float) plus w0; frexp takes d0 plus x0.
        self.register(
            "ldexp",
            stub_handler(|a, _, _| {
                let x = f64::from_bits(a.fp[0]);
                // SAFETY: standard host C ABI with only scalar arguments.
                let y = if x.is_finite() && x != 0.0 {
                    unsafe { host_ldexp(x, a.args[0] as i32) }
                } else {
                    x
                };
                if x.is_finite() && x != 0.0 && (y.is_infinite() || y == 0.0) {
                    StubOutcome::ReturnFloatWithErrno {
                        bits: y.to_bits(),
                        errno: 34,
                    }
                } else {
                    StubOutcome::ReturnFloat(y.to_bits())
                }
            }),
        );
        self.register(
            "ldexpf",
            stub_handler(|a, _, _| {
                let x = f32::from_bits(a.fp[0] as u32);
                // SAFETY: standard host C ABI with only scalar arguments.
                let y = if x.is_finite() && x != 0.0 {
                    unsafe { host_ldexpf(x, a.args[0] as i32) }
                } else {
                    x
                };
                let bits = u64::from(y.to_bits());
                if x.is_finite() && x != 0.0 && (y.is_infinite() || y == 0.0) {
                    StubOutcome::ReturnFloatWithErrno { bits, errno: 34 }
                } else {
                    StubOutcome::ReturnFloat(bits)
                }
            }),
        );
        self.register(
            "frexp",
            stub_handler(|a, mem, _| {
                let dst = a.args[0];
                if dst == 0 || !mem.is_mapped(dst, 4) {
                    return StubOutcome::ReturnFloatWithErrno {
                        bits: f64::NAN.to_bits(),
                        errno: 14,
                    };
                }
                let x = f64::from_bits(a.fp[0]);
                let mut exponent = 0i32;
                // SAFETY: the C out pointer targets our own stack, never guest memory.
                let y = if x.is_finite() && x != 0.0 {
                    unsafe { host_frexp(x, &mut exponent) }
                } else {
                    x
                };
                if mem.write_u32(dst, exponent as u32).is_err() {
                    return StubOutcome::ReturnFloatWithErrno {
                        bits: f64::NAN.to_bits(),
                        errno: 14,
                    };
                }
                StubOutcome::ReturnFloat(y.to_bits())
            }),
        );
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
        // Documented dlopen refusal plus the per-thread dlerror condition; see
        // stubs/os_dlopen_refusal.rs for the rules and their sources.
        os_dlopen_refusal::install(self);
        self.register(
            "dlsym",
            stub_handler(|a: &StubArgs, mem: &mut GuestMemory, _o| {
                let sym = mem.read_cstring(a.args[1], 256).unwrap_or_default();
                eprintln!("[wineglass:dlsym] dlsym({sym:?}) -> NULL");
                StubOutcome::Return(0)
            }),
        );
        // ---- heap stubs (shared bump + free-list allocator) ----
        let heap = std::sync::Arc::new(std::sync::Mutex::new(HeapState::new()));
        let trace_allocations = std::env::var_os("WINEGLASS_ALLOCATIONS").is_some();
        strdup::install(self, heap.clone());
        stdio_extra::printf::install(self, heap.clone());
        stdio_extra::math_extra::install(self);
        libcxx::install(self, heap.clone());
        libcxx_threads::install(self, heap.clone());
        for symbol in ["malloc", "_Znwm", "_Znam"] {
            let h = heap.clone();
            self.register(
                symbol,
                stub_handler(move |a: &StubArgs, _m, _o| {
                    let mut g = h.lock().unwrap();
                    let p = g.alloc(a.args[0]);
                    if trace_allocations || (p == 0) {
                        eprintln!(
                            "[wineglass:stub] malloc({}) -> 0x{p:x} call_site=0x{:x}",
                            a.args[0], a.call_site
                        );
                    }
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
                    if trace_allocations || (p == 0) {
                        eprintln!(
                            "[wineglass:stub] calloc({}, {}) -> 0x{p:x} call_site=0x{:x}",
                            a.args[0], a.args[1], a.call_site
                        );
                    }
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
                if new_ptr == 0 || verbose_runtime_trace || trace_allocations {
                    eprintln!("[wineglass:stub] realloc(0x{ptr:x}, {new_size}) -> 0x{new_ptr:x} call_site=0x{:x}", a.call_site);
                }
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
        // ---- Guest environment (Darwin getenv/setenv/unsetenv/putenv) ----
        // Semantics live in os_getenv_setenv; this bridges guest memory, the
        // guest heap and the errno return convention.
        struct EnvironmentHeap<'a> {
            heap: &'a std::sync::Arc<std::sync::Mutex<HeapState>>,
            mem: &'a mut GuestMemory,
        }
        impl os_getenv_setenv::GuestHeap for EnvironmentHeap<'_> {
            fn alloc(&mut self, bytes: u64) -> u64 {
                self.heap.lock().unwrap().alloc(bytes)
            }
            fn free(&mut self, pointer: u64) {
                self.heap.lock().unwrap().free(pointer);
            }
            fn write(&mut self, pointer: u64, bytes: &[u8]) -> bool {
                self.mem.write_bytes(pointer, bytes).is_ok()
            }
        }
        fn read_argument(mem: &GuestMemory, pointer: u64) -> Result<Option<String>, u32> {
            if pointer == 0 {
                return Ok(None);
            }
            mem.read_cstring(pointer, 4096)
                .map(Some)
                .map_err(|_| os_getenv_setenv::EFAULT)
        }
        // The launcher seeds this with the app container's HOME/TMPDIR/LANG;
        // until it does, getenv keeps answering NULL exactly as before.
        let environment =
            std::sync::Arc::new(std::sync::Mutex::new(os_getenv_setenv::Environment::new()));
        {
            let environment = environment.clone();
            self.register(
                "getenv",
                stub_handler(move |a: &StubArgs, mem: &mut GuestMemory, _o| {
                    let name = match read_argument(mem, a.args[0]) {
                        Ok(name) => name,
                        Err(_) => return StubOutcome::Return(0),
                    };
                    StubOutcome::Return(
                        environment
                            .lock()
                            .unwrap()
                            .getenv(name.as_deref())
                            .unwrap_or(0),
                    )
                }),
            );
        }
        {
            let environment = environment.clone();
            let heap = heap.clone();
            self.register(
                "setenv",
                stub_handler(move |a: &StubArgs, mem: &mut GuestMemory, _o| {
                    let failure = |errno| StubOutcome::ReturnWithErrno {
                        value: (-1i64) as u64,
                        errno,
                    };
                    let name = match read_argument(mem, a.args[0]) {
                        Ok(name) => name,
                        Err(errno) => return failure(errno),
                    };
                    let value = match read_argument(mem, a.args[1]) {
                        Ok(value) => value,
                        Err(errno) => return failure(errno),
                    };
                    let mut guest = EnvironmentHeap { heap: &heap, mem };
                    match environment.lock().unwrap().setenv(
                        name.as_deref(),
                        value.as_deref(),
                        a.args[2] != 0,
                        &mut guest,
                    ) {
                        Ok(()) => StubOutcome::Return(0),
                        Err(errno) => failure(errno),
                    }
                }),
            );
        }
        {
            let environment = environment.clone();
            let heap = heap.clone();
            self.register(
                "unsetenv",
                stub_handler(move |a: &StubArgs, mem: &mut GuestMemory, _o| {
                    let failure = |errno| StubOutcome::ReturnWithErrno {
                        value: (-1i64) as u64,
                        errno,
                    };
                    let name = match read_argument(mem, a.args[0]) {
                        Ok(name) => name,
                        Err(errno) => return failure(errno),
                    };
                    let mut guest = EnvironmentHeap { heap: &heap, mem };
                    match environment
                        .lock()
                        .unwrap()
                        .unsetenv(name.as_deref(), &mut guest)
                    {
                        Ok(_) => StubOutcome::Return(0),
                        Err(errno) => failure(errno),
                    }
                }),
            );
        }
        {
            let environment = environment.clone();
            let heap = heap.clone();
            self.register(
                "putenv",
                stub_handler(move |a: &StubArgs, mem: &mut GuestMemory, _o| {
                    let failure = |errno| StubOutcome::ReturnWithErrno {
                        value: (-1i64) as u64,
                        errno,
                    };
                    let string = match read_argument(mem, a.args[0]) {
                        Ok(string) => string,
                        Err(errno) => return failure(errno),
                    };
                    let mut guest = EnvironmentHeap { heap: &heap, mem };
                    match string {
                        None => failure(os_getenv_setenv::EINVAL),
                        Some(string) => match environment
                            .lock()
                            .unwrap()
                            .putenv(Some(&string), &mut guest)
                        {
                            Ok(()) => StubOutcome::Return(0),
                            Err(errno) => failure(errno),
                        },
                    }
                }),
            );
        }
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
            "ftime",
            stub_handler(|a, mem, _| {
                let t = wineglass_host::unix_time();
                let minutes_west = (-wineglass_host::local_time().utc_offset_secs / 60) as i16;
                // Darwin ARM64 timeb: time_t, unsigned short, short, short,
                // followed by two padding bytes that are not written.
                let mut record = [0; 14];
                record[..8].copy_from_slice(&t.secs.to_le_bytes());
                record[8..10].copy_from_slice(&((t.nanos / 1_000_000) as u16).to_le_bytes());
                record[10..12].copy_from_slice(&minutes_west.to_le_bytes());
                StubOutcome::Return(
                    if a.args[0] != 0 && mem.write_bytes(a.args[0], &record).is_ok() {
                        0
                    } else {
                        u64::MAX
                    },
                )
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
                // Darwin: REALTIME=0, MONOTONIC_RAW=4, MONOTONIC_RAW_APPROX=5,
                // MONOTONIC=6, UPTIME_RAW=8, UPTIME_RAW_APPROX=9. The clockid
                // is a 32-bit clockid_t; anything else is EINVAL.
                let (secs, nanos) = match clk_id as u32 {
                    4 | 5 | 6 | 8 | 9 => {
                        let ns = wineglass_host::monotonic_nanos();
                        (ns / 1_000_000_000, ns % 1_000_000_000)
                    }
                    0 => {
                        let t = wineglass_host::unix_time();
                        (t.secs as u64, t.nanos as u64)
                    }
                    _ => {
                        return StubOutcome::ReturnWithErrno {
                            value: u64::MAX,
                            errno: 22,
                        };
                    }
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
            stub_handler(
                |a: &StubArgs, mem: &mut GuestMemory, _o| match os_mach_timebase_info::plan(
                    a.args[0],
                    os_mach_timebase_info::Timebase::NANOSECOND,
                ) {
                    os_mach_timebase_info::Plan::NullOutPointer => {
                        StubOutcome::Return(os_mach_timebase_info::KERN_INVALID_ADDRESS)
                    }
                    os_mach_timebase_info::Plan::Write(bytes) => {
                        StubOutcome::Return(os_mach_timebase_info::write_outcome(
                            mem.write_bytes(a.args[0], &bytes).is_ok(),
                        ))
                    }
                },
            ),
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
        self.install_guest_addrinfo(wineglass_host::net::bounded_dns::BoundedDns::offline());
    }
}

/// Guest heap region (mapped by the loader; handlers only hand out pointers).
pub const HEAP_BASE: u64 = 0x3000_0000;
pub const HEAP_SIZE: u64 = 0x1000_0000; // 256 MiB of sparse guest address space

pub struct HeapState {
    bump: u64,
    freed: std::collections::VecDeque<(u64, u64)>,
    // May be stale above the true maximum; never lower. Tighten after a miss.
    free_upper_bound: u64,
    #[cfg(test)]
    free_probes: u64,
    live: std::collections::HashMap<u64, u64>,
}
impl HeapState {
    pub fn new() -> Self {
        Self {
            // Keep general allocations clear of framework metadata and objects.
            bump: HEAP_BASE + 0x10_0000,
            freed: std::collections::VecDeque::new(),
            free_upper_bound: 0,
            #[cfg(test)]
            free_probes: 0,
            live: std::collections::HashMap::new(),
        }
    }
    fn round16(n: u64) -> u64 {
        ((n.max(1)) + 15) & !15u64
    }
    fn push_free(&mut self, ptr: u64, size: u64) {
        self.free_upper_bound = self.free_upper_bound.max(size);
        self.freed.push_back((ptr, size));
    }

    fn first_fit(&mut self, want: u64) -> Option<usize> {
        if self.free_upper_bound < want {
            return None;
        }
        let mut largest = 0;
        #[cfg(test)]
        let probes = &mut self.free_probes;
        let pos = self.freed.iter().position(|&(_, size)| {
            #[cfg(test)]
            {
                *probes += 1;
            }
            largest = largest.max(size);
            size >= want
        });
        if pos.is_none() {
            self.free_upper_bound = largest;
        }
        pos
    }

    pub fn alloc(&mut self, size: u64) -> u64 {
        if size > HEAP_SIZE {
            return 0;
        }
        let want = Self::round16(size);
        if let Some(pos) = self.first_fit(want) {
            let (ptr, sz) = self.freed.remove(pos).expect("first-fit index");
            if sz > want + 16 {
                self.push_free(ptr + want, sz - want);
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
            self.push_free(ptr, Self::round16(sz));
        }
    }
}
impl Default for HeapState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
#[test]
fn heap_first_fit_keeps_free_order_and_skips_repeated_impossible_scans() {
    let mut heap = HeapState::new();
    let first = heap.alloc(16);
    let largest = heap.alloc(128);
    let second = heap.alloc(16);
    let third = heap.alloc(16);
    for ptr in [first, largest, second, third] {
        heap.free(ptr);
    }
    assert_eq!(heap.alloc(128), largest);
    assert_eq!(heap.free_probes, 2);

    // Stale 128-byte bound permits one scan, then shrinks to 16.
    let before = heap.free_probes;
    assert_ne!(heap.alloc(64), 0);
    assert_eq!(heap.free_probes - before, 3);
    let before = heap.free_probes;
    for _ in 0..50 {
        assert_ne!(heap.alloc(64), 0);
    }
    assert_eq!(heap.free_probes, before);

    // Interior removals never change the first-fit order among remaining blocks.
    assert_eq!(heap.alloc(16), first);
    assert_eq!(heap.alloc(16), second);
    assert_eq!(heap.alloc(16), third);

    // Freeing a larger block raises the bound back to a useful value.
    heap.free(largest);
    assert_eq!(heap.alloc(32), largest);
    assert_eq!(heap.alloc(32), largest + 32);
}

fn guest_strlen(mem: &GuestMemory, ptr: u64) -> Option<u64> {
    // The limit is a maximum string length; include its possible terminator.
    mem.find_nul(ptr, 1_000_001).ok().flatten()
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

// Bound guest-controlled field sizes so formatting cannot request huge padding.
const MAX_GUEST_FORMAT_FIELD: usize = 4096;

fn guest_decimal_field(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> usize {
    let mut value = 0usize;
    while let Some(digit) = chars.peek().and_then(|c| c.to_digit(10)) {
        chars.next();
        value = (10 * value + digit as usize).min(MAX_GUEST_FORMAT_FIELD);
    }
    value
}

struct GuestIntegerField {
    width: usize,
    precision: Option<usize>,
    left: bool,
    zero: bool,
}

impl GuestIntegerField {
    fn append(&self, out: &mut String, prefix: &str, digits: &str, is_zero: bool) {
        let digits = if is_zero && self.precision == Some(0) {
            ""
        } else {
            digits
        };
        let precision_zeros = self.precision.unwrap_or(0).saturating_sub(digits.len());
        let padding = self
            .width
            .saturating_sub(prefix.len() + digits.len() + precision_zeros);
        let width_zeros = self.zero && !self.left && self.precision.is_none();
        if !self.left && !width_zeros {
            out.extend(std::iter::repeat_n(' ', padding));
        }
        out.push_str(prefix);
        out.extend(std::iter::repeat_n(
            '0',
            precision_zeros + if width_zeros { padding } else { 0 },
        ));
        out.push_str(digits);
        if self.left {
            out.extend(std::iter::repeat_n(' ', padding));
        }
    }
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
        if chars.peek() == Some(&'%') {
            chars.next();
            out.push('%');
            continue;
        }
        let mut left = false;
        let mut zero = false;
        let mut plus = false;
        let mut space = false;
        let mut alternate = false;
        while let Some(flag @ ('-' | '+' | ' ' | '#' | '0')) = chars.peek().copied() {
            chars.next();
            match flag {
                '-' => left = true,
                '+' => plus = true,
                ' ' => space = true,
                '#' => alternate = true,
                '0' => zero = true,
                _ => unreachable!(),
            }
        }
        let width = if chars.peek() == Some(&'*') {
            chars.next();
            let requested = next_arg(mem) as i32;
            left |= requested < 0;
            (requested.unsigned_abs() as usize).min(MAX_GUEST_FORMAT_FIELD)
        } else {
            guest_decimal_field(&mut chars)
        };
        let mut precision = None;
        if chars.peek() == Some(&'.') {
            chars.next();
            precision = if chars.peek() == Some(&'*') {
                chars.next();
                let requested = next_arg(mem) as i32;
                (requested >= 0).then(|| (requested as usize).min(MAX_GUEST_FORMAT_FIELD))
            } else {
                Some(guest_decimal_field(&mut chars))
            };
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
        let field = GuestIntegerField {
            width,
            precision,
            left,
            zero,
        };
        match spec {
            '%' => out.push('%'),
            's' => out.push_str(&mem.read_cstring(raw, 8192).unwrap_or_default()),
            'c' => out.push((raw as u8) as char),
            'd' | 'i' => {
                let v = if long > 0 {
                    raw as i64
                } else {
                    raw as i32 as i64
                };
                let prefix = if v < 0 {
                    "-"
                } else if plus {
                    "+"
                } else if space {
                    " "
                } else {
                    ""
                };
                field.append(&mut out, prefix, &v.unsigned_abs().to_string(), v == 0);
            }
            'u' | 'x' | 'X' => {
                let v = if long > 0 { raw } else { raw as u32 as u64 };
                let prefix = if alternate && v != 0 {
                    match spec {
                        'x' => "0x",
                        'X' => "0X",
                        _ => "",
                    }
                } else {
                    ""
                };
                let digits = match spec {
                    'x' => format!("{v:x}"),
                    'X' => format!("{v:X}"),
                    _ => v.to_string(),
                };
                field.append(&mut out, prefix, &digits, v == 0);
            }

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
    #[test]
    fn dispatch_borrows_call_name_and_resolves_current_handler_each_time() {
        let mut registry = StubRegistry::new();
        let mut memory = GuestMemory::new();
        let name = String::from("_alias_probe");
        let pointer = name.as_ptr() as usize;
        let new_handler = |value| {
            stub_handler(move |args, _, _| {
                assert_eq!(args.name.as_ptr() as usize, pointer);
                StubOutcome::Return(value)
            })
        };

        registry.register("alias_probe", new_handler(1));
        assert_eq!(
            registry.dispatch(&name, [0; 8], 7, 0, 0, &mut memory),
            Some(StubOutcome::Return(1))
        );
        registry.register("_alias_probe", new_handler(2));
        assert_eq!(
            registry.dispatch(&name, [1; 8], 8, 0, 0, &mut memory),
            Some(StubOutcome::Return(2))
        );
        registry.register("_alias_probe", new_handler(3));
        assert_eq!(
            registry.dispatch(&name, [2; 8], 9, 0, 0, &mut memory),
            Some(StubOutcome::Return(3))
        );
        assert_eq!(
            registry.dispatch("_not_registered", [3; 8], 10, 0, 0, &mut memory),
            None
        );
        let history = registry.log.snapshot();
        assert_eq!(history.len(), 4);
        assert_eq!(history[0].name, name);
        assert_eq!(history[0].call_site, 7);
        assert_eq!(history[2].args, [2; 8]);
        assert_eq!(history[3].name, "_not_registered");
    }

    #[test]
    fn memcmp_preserves_unsigned_order_and_rejects_unmapped_ranges() {
        let mut r = StubRegistry::with_builtins();
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x3000);
        mem.map_region(0x5000, 0x3000);
        let mut call = |a, b, n, m: &mut GuestMemory| {
            r.dispatch("_memcmp", [a, b, n, 0, 0, 0, 0, 0], 0, 0, 0, m)
                .unwrap()
        };
        assert_eq!(call(0, 0, 0, &mut mem), StubOutcome::Return(0));
        assert_eq!(call(0x1ffe, 0x5ffb, 6400, &mut mem), StubOutcome::Return(0));
        mem.write_bytes(0x2001, &[250]).unwrap();
        mem.write_bytes(0x5ffe, &[2]).unwrap();
        assert_eq!(
            call(0x1ffe, 0x5ffb, 6400, &mut mem),
            StubOutcome::Return(248)
        );
        assert_eq!(
            call(0x5ffb, 0x1ffe, 6400, &mut mem),
            StubOutcome::Return((-248i64) as u64)
        );
        assert_eq!(
            call(0x1ffe, 0x8000, 1, &mut mem),
            StubOutcome::ReturnWithErrno {
                value: u64::MAX,
                errno: 14
            }
        );
    }

    use super::*;
    use crate::memory::GuestMemory;

    #[test]
    fn localeconv_has_stable_decimal_and_grouping_strings() {
        let mut reg = StubRegistry::with_builtins();
        let mut mem = GuestMemory::new();
        let mut last = None;
        for _ in 0..2 {
            let Some(StubOutcome::Return(base)) =
                reg.dispatch("localeconv", [0; 8], 0, 0, 0, &mut mem)
            else {
                panic!()
            };
            assert_eq!(last.get_or_insert(base), &base);
            assert_eq!(
                mem.read_cstring(mem.read_u64(base).unwrap(), 2).unwrap(),
                "."
            );
            assert_eq!(
                mem.read_cstring(mem.read_u64(base + 8).unwrap(), 2)
                    .unwrap(),
                ""
            );
        }
    }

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
    fn heap_can_hold_a_large_surface_and_keep_boundaries() {
        let mut heap = HeapState::new();
        let image = heap.alloc(24 * 1024 * 1024);
        assert!(image >= HEAP_BASE + 0x10_0000);
        let object = heap.alloc(328);
        assert!(object >= image + 24 * 1024 * 1024);
        assert!(object + 328 < HEAP_BASE + HEAP_SIZE - 0x3000);
        assert_eq!(heap.alloc(HEAP_SIZE), 0);
    }

    #[test]
    fn strdup_owns_a_raw_byte_copy_and_can_be_freed_by_libc() {
        let mut stubs = StubRegistry::with_builtins();
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x1000);
        mem.map_region(0x2000, 0x1000);
        mem.map_region(HEAP_BASE, HEAP_SIZE);
        mem.write_bytes(0x1fff, &[0x80]).unwrap();
        mem.write_bytes(0x2000, &[0xff, b'x', 0, b'!']).unwrap();
        let duplicate = stubs.dispatch("_strdup", [0x1fff, 0, 0, 0, 0, 0, 0, 0], 0, 0, 0, &mut mem);
        let Some(StubOutcome::Return(pointer)) = duplicate else {
            panic!("expected strdup to return a guest pointer, got {duplicate:?}");
        };
        assert_ne!(pointer, 0);
        assert_ne!(pointer, 0x1fff);
        assert_eq!(mem.read_bytes(pointer, 4).unwrap(), [0x80, 0xff, b'x', 0]);
        mem.write_bytes(0x2000, b"z").unwrap();
        assert_eq!(mem.read_bytes(pointer, 4).unwrap(), [0x80, 0xff, b'x', 0]);
        let call = |r: &mut StubRegistry, m: &mut GuestMemory, name, x| {
            r.dispatch(name, [x, 0, 0, 0, 0, 0, 0, 0], 0, 0, 0, m)
        };
        assert_eq!(
            call(&mut stubs, &mut mem, "_free", pointer),
            Some(StubOutcome::Return(0))
        );
        assert_eq!(
            call(&mut stubs, &mut mem, "_malloc", 4),
            Some(StubOutcome::Return(pointer))
        );
        let Some(StubOutcome::Return(empty)) = call(&mut stubs, &mut mem, "_strdup", 0x2100) else {
            panic!("strdup of an empty string must still allocate");
        };
        assert_ne!(empty, 0);
        assert_eq!(mem.read_bytes(empty, 1).unwrap(), [0]);
    }

    #[test]
    fn strdup_reports_bad_memory_and_allocation_exhaustion_without_a_partial_copy() {
        let mut stubs = StubRegistry::with_builtins();
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x1000);
        mem.map_region(HEAP_BASE, HEAP_SIZE);
        mem.write_bytes(0x1fff, b"x").unwrap();
        let call = |r: &mut StubRegistry, m: &mut GuestMemory, name, x| {
            r.dispatch(name, [x, 0, 0, 0, 0, 0, 0, 0], 0, 0, 0, m)
        };
        for source in [0, 0x1fff] {
            assert_eq!(
                call(&mut stubs, &mut mem, "_strdup", source),
                Some(StubOutcome::ReturnWithErrno {
                    value: 0,
                    errno: 14
                })
            );
        }
        let Some(StubOutcome::Return(last_allocation)) = call(
            &mut stubs,
            &mut mem,
            "_malloc",
            HEAP_SIZE - 0x10_0000 - 0x3000,
        ) else {
            panic!("malloc must exist")
        };
        assert_ne!(
            last_allocation, 0,
            "invalid source did not consume guest heap"
        );
        assert_eq!(
            call(&mut stubs, &mut mem, "_strdup", 0x1000),
            Some(StubOutcome::ReturnWithErrno {
                value: 0,
                errno: 12
            })
        );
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
    fn string_at_returns_checked_guest_character_references() {
        let mut reg = StubRegistry::with_builtins();
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x1000);
        let mut short = [0; 24];
        short[..3].copy_from_slice(b"abc");
        short[23] = 3;
        mem.write_bytes(0x1000, &short).unwrap();
        let mut long = [0; 24];
        long[..8].copy_from_slice(&0x1800u64.to_le_bytes());
        long[8..16].copy_from_slice(&32u64.to_le_bytes());
        long[16..].copy_from_slice(&((1u64 << 63) | 48).to_le_bytes());
        mem.write_bytes(0x1100, &long).unwrap();
        mem.write_bytes(0x1800, &[b'x'; 32]).unwrap();
        let mut at =
            |sig, ptr, idx| reg.dispatch(sig, [ptr, idx, 0, 0, 0, 0, 0, 0], 0, 0, 0, &mut mem);
        let mutable = "__ZNSt3__112basic_stringIcNS_11char_traitsIcEENS_9allocatorIcEEE2atEm";
        let constant = "__ZNKSt3__112basic_stringIcNS_11char_traitsIcEENS_9allocatorIcEEE2atEm";
        assert_eq!(at(mutable, 0x1000, 1), Some(StubOutcome::Return(0x1001)));
        assert_eq!(at(constant, 0x1100, 31), Some(StubOutcome::Return(0x181f)));
        assert_eq!(at(mutable, 0x1000, 3), Some(StubOutcome::Exit(134)));
        assert_eq!(at(constant, 0x1100, 32), Some(StubOutcome::Exit(134)));
        assert_eq!(at(constant, 0x2000, 0), Some(StubOutcome::Exit(134)));
    }

    #[test]
    fn strtok_updates_guest_bytes_and_resumes_with_current_delimiters() {
        let mut reg = StubRegistry::with_builtins();
        let mut independent = StubRegistry::with_builtins();
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x1000);
        mem.write_bytes(0x1000, b",a,,b;c\0").unwrap();
        mem.write_bytes(0x1100, b",\0").unwrap();
        mem.write_bytes(0x1110, b",;\0").unwrap();
        mem.write_bytes(0x1120, b"\0").unwrap();
        let next = |reg: &mut StubRegistry, mem: &mut GuestMemory, p, delim| match reg.dispatch(
            "_strtok",
            [p, delim, 0, 0, 0, 0, 0, 0],
            0,
            0,
            0,
            mem,
        ) {
            Some(StubOutcome::Return(out)) => out,
            result => panic!("missing strtok: {result:?}"),
        };
        assert_eq!(next(&mut reg, &mut mem, 0x1000, 0x1100), 0x1001);
        assert_eq!(mem.read_bytes(0x1002, 1).unwrap(), [0]);
        assert_eq!(next(&mut independent, &mut mem, 0, 0x1110), 0);
        assert_eq!(next(&mut reg, &mut mem, 0, 0x1110), 0x1004);
        assert_eq!(mem.read_bytes(0x1005, 1).unwrap(), [0]);
        assert_eq!(next(&mut reg, &mut mem, 0, 0x1120), 0x1006);
        assert_eq!(next(&mut reg, &mut mem, 0, 0x1100), 0);
        mem.write_bytes(0x1200, &[0xff, b';', b'Z', 0]).unwrap();
        assert_eq!(next(&mut reg, &mut mem, 0x1200, 0x1110), 0x1200);
        assert_eq!(mem.read_bytes(0x1200, 2).unwrap(), [0xff, 0]);
        assert_eq!(next(&mut reg, &mut mem, 0, 0x1110), 0x1202);
        assert_eq!(next(&mut reg, &mut mem, 0, 0x1110), 0);
    }

    #[test]
    fn sscanf_scansets_parse_urls_like_libcurl() {
        let mut reg = StubRegistry::with_builtins();
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x2000);
        mem.map_region(0x8000, 0x1000);
        mem.write_bytes(0x1000, b"https://www.boomlings.com/database/x.php\0")
            .unwrap();
        mem.write_bytes(0x1100, b"%15[^\n/:]://%c%[^\n]\0").unwrap();
        for (i, dst) in [0x1800u64, 0x1900, 0x1a00].into_iter().enumerate() {
            mem.write_u64(0x8000 + i as u64 * 8, dst).unwrap();
        }
        let args = [0x1000, 0x1100, 0, 0, 0, 0, 0, 0];
        assert_eq!(
            reg.dispatch("_sscanf", args, 0, 0, 0x8000, &mut mem),
            Some(StubOutcome::Return(3))
        );
        assert_eq!(mem.read_cstring(0x1800, 32).unwrap(), "https");
        assert_eq!(mem.read_bytes(0x1900, 1).unwrap(), b"w");
        assert_eq!(
            mem.read_cstring(0x1a00, 64).unwrap(),
            "ww.boomlings.com/database/x.php"
        );
    }

    #[test]
    fn sscanf_reads_bitmap_font_numbers_from_darwin_destinations() {
        let mut reg = StubRegistry::with_builtins();
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x2000);
        mem.map_region(0x8000, 0x1000);
        mem.write_bytes(0x1000, b"padding=1,-2,3,4\r\n\0").unwrap();
        mem.write_bytes(0x1100, b" padding=%d,%d,%d,%d\0").unwrap();
        for (i, dst) in [0x1800, 0x1804, 0x1808, 0x180c].into_iter().enumerate() {
            mem.write_u64(0x8000 + i as u64 * 8, dst).unwrap();
        }
        let args = [0x1000, 0x1100, 0, 0, 0, 0, 0, 0];
        assert_eq!(
            reg.dispatch("_sscanf", args, 0, 0, 0x8000, &mut mem),
            Some(StubOutcome::Return(4))
        );
        assert_eq!(mem.read_u32(0x1804).unwrap() as i32, -2);
        assert_eq!(mem.read_u32(0x180c).unwrap(), 4);

        mem.write_bytes(0x1000, b"id=23 x=1.25e1 xoffset=-7\0")
            .unwrap();
        mem.write_bytes(0x1100, b"id=%u x=%f xoffset=%hd\0")
            .unwrap();
        mem.write_u32(0x1808, u32::MAX).unwrap();
        assert_eq!(
            reg.dispatch("_sscanf", args, 0, 0, 0x8000, &mut mem),
            Some(StubOutcome::Return(3))
        );
        assert_eq!(mem.read_u32(0x1800).unwrap(), 23);
        assert_eq!(f32::from_bits(mem.read_u32(0x1804).unwrap()), 12.5);
        assert_eq!(mem.read_u32(0x1808).unwrap(), 0xffff_fff9);

        mem.write_bytes(0x1000, b"id=24 !\0").unwrap();
        mem.write_u32(0x1804, 0xdecafbad).unwrap();
        assert_eq!(
            reg.dispatch("_sscanf", args, 0, 0, 0x8000, &mut mem),
            Some(StubOutcome::Return(1))
        );
        assert_eq!(mem.read_u32(0x1804).unwrap(), 0xdecafbad);

        mem.write_bytes(0x1000, b" \t\0").unwrap();
        mem.write_bytes(0x1100, b"%d\0").unwrap();
        assert_eq!(
            reg.dispatch("_sscanf", args, 0, 0, 0x8000, &mut mem),
            Some(StubOutcome::Return(u32::MAX as u64))
        );
        mem.write_bytes(0x1000, b"x\0").unwrap();
        assert_eq!(
            reg.dispatch("_sscanf", args, 0, 0, 0x8000, &mut mem),
            Some(StubOutcome::Return(0))
        );
    }

    #[test]
    fn hot_libc_success_trace_is_opt_in() {
        // A subprocess lets this test inspect actual stderr without mutating
        // process-wide environment or capturing unrelated parallel tests.
        const CHILD: &str = "WINEGLASS_RUNTIME_TRACE_TEST_CHILD";
        const VERBOSE: &str = "WINEGLASS_VERBOSE_RUNTIME_TRACE";
        if let Ok(iterations) = std::env::var(CHILD) {
            let count = iterations.parse::<usize>().unwrap().clamp(1, 10_000);
            let mut reg = StubRegistry::with_builtins();
            let mut mem = GuestMemory::new();
            mem.map_region(0x1000, 0x1000);
            mem.map_region(HEAP_BASE, HEAP_SIZE);
            mem.write_bytes(0x1000, b"frame_%02d\0").unwrap();
            mem.write_u64(0x1010, 7).unwrap();
            let Some(StubOutcome::Return(mut p)) =
                reg.dispatch("malloc", [16, 0, 0, 0, 0, 0, 0, 0], 0, 0, 0, &mut mem)
            else {
                panic!("invalid malloc outcome");
            };
            assert_ne!(p, 0);
            mem.write_u32(p, 0x1234_5678).unwrap();
            let start = std::time::Instant::now();
            for _ in 0..count {
                assert_eq!(
                    reg.dispatch(
                        "snprintf",
                        [0x1040, 32, 0x1000, 0, 0, 0, 0, 0],
                        0xcafe,
                        0,
                        0x1010,
                        &mut mem
                    ),
                    Some(StubOutcome::Return(8))
                );
                let Some(StubOutcome::Return(new)) =
                    reg.dispatch("realloc", [p, 32, 0, 0, 0, 0, 0, 0], 0xbeef, 0, 0, &mut mem)
                else {
                    panic!("invalid realloc outcome");
                };
                assert_ne!(new, 0);
                p = new;
            }
            if count > 1 {
                println!(
                    "stub_trace_bench={count} pairs elapsed_us={}",
                    start.elapsed().as_micros()
                );
            }
            assert_eq!(mem.read_cstring(0x1040, 32).unwrap(), "frame_07");
            assert_eq!(mem.read_u32(p).unwrap(), 0x1234_5678);
            assert_eq!(
                reg.dispatch(
                    "realloc",
                    [p, HEAP_SIZE + 1, 0, 0, 0, 0, 0, 0],
                    0xf00d,
                    0,
                    0,
                    &mut mem
                ),
                Some(StubOutcome::Return(0))
            );
            return;
        }

        for (verbose, allocations, formatting_expected, allocations_expected) in [
            (None, false, false, false),
            (Some("0"), false, false, false),
            (Some("1"), false, true, true),
            (None, true, false, true),
        ] {
            let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
            cmd.args([
                "--exact",
                "stubs::tests::hot_libc_success_trace_is_opt_in",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env_remove(VERBOSE)
            .env_remove("WINEGLASS_ALLOCATIONS");
            if let Some(value) = verbose {
                cmd.env(VERBOSE, value);
            }
            if allocations {
                cmd.env("WINEGLASS_ALLOCATIONS", "1");
            }
            let out = cmd.output().unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "child test failed: {stderr}");
            assert_eq!(
                stderr.contains("snprintf -> \"frame_07\" call_site=0xcafe"),
                formatting_expected,
                "{stderr}"
            );
            assert_eq!(
                stderr.contains("call_site=0xbeef"),
                allocations_expected,
                "{stderr}"
            );
            assert!(stderr.contains("-> 0x0 call_site=0xf00d"), "{stderr}");
        }
    }

    #[test]
    fn strtod_returns_the_first_unconsumed_guest_byte() {
        let mut reg = StubRegistry::with_builtins();
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x2000);
        mem.write_bytes(0x1000, b" -1.5e2,42\0").unwrap();
        let val = reg.dispatch(
            "strtod",
            [0x1000, 0x1100, 0, 0, 0, 0, 0, 0],
            0,
            0,
            0,
            &mut mem,
        );
        assert_eq!(val, Some(StubOutcome::ReturnFloat((-150f64).to_bits())));
        assert_eq!(mem.read_u64(0x1100).unwrap(), 0x1007);
    }

    #[test]
    fn snprintf_pads_guest_integer_fields() {
        let mut reg = StubRegistry::with_builtins();
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x2000);
        mem.map_region(0x8000, 0x1000);
        mem.write_bytes(0x1000, b"frame_%02d_%03i.png\0").unwrap();
        mem.write_u64(0x8000, 1).unwrap();
        mem.write_u64(0x8008, 1).unwrap();
        let output = reg
            .dispatch(
                "snprintf",
                [0x1800, 64, 0x1000, 0, 0, 0, 0, 0],
                0,
                0,
                0x8000,
                &mut mem,
            )
            .unwrap();
        assert_eq!(output, StubOutcome::Return(16));
        assert_eq!(mem.read_cstring(0x1800, 64).unwrap(), "frame_01_001.png");
        let truncated = reg
            .dispatch(
                "snprintf",
                [0x1800, 9, 0x1000, 0, 0, 0, 0, 0],
                0,
                0,
                0x8000,
                &mut mem,
            )
            .unwrap();
        assert_eq!(truncated, StubOutcome::Return(16));
        assert_eq!(mem.read_bytes(0x1800, 9).unwrap(), b"frame_01\0");

        mem.write_bytes(0x1000, b"%+06d|%0*d|%-5u|%05.3x|%%|%d\0")
            .unwrap();
        for (i, slot) in [(-12i32) as u32 as u64, 4, 9, 3, 10, 7]
            .into_iter()
            .enumerate()
        {
            mem.write_u64(0x8000 + i as u64 * 8, slot).unwrap();
        }
        reg.dispatch(
            "snprintf",
            [0x1800, 64, 0x1000, 0, 0, 0, 0, 0],
            0,
            0,
            0x8000,
            &mut mem,
        )
        .unwrap();
        assert_eq!(
            mem.read_cstring(0x1800, 64).unwrap(),
            "-00012|0009|3    |  00a|%|7"
        );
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
    fn ftime_writes_darwin_timeb_and_preserves_padding() {
        let mut reg = StubRegistry::with_builtins();
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x1000);
        mem.write_bytes(0x1100, &[0xa5; 16]).unwrap();
        let before = wineglass_host::unix_time().secs;
        let result = reg.dispatch("ftime", [0x1100, 0, 0, 0, 0, 0, 0, 0], 0, 0, 0, &mut mem);
        let after = wineglass_host::unix_time().secs;
        assert_eq!(result, Some(StubOutcome::Return(0)));
        let record = mem.read_bytes(0x1100, 16).unwrap();
        let sec = i64::from_le_bytes(record[..8].try_into().unwrap());
        assert!((before..=after).contains(&sec));
        assert!(u16::from_le_bytes(record[8..10].try_into().unwrap()) < 1000);
        assert_eq!(
            i16::from_le_bytes(record[10..12].try_into().unwrap()),
            (-wineglass_host::local_time().utc_offset_secs / 60) as i16
        );
        assert_eq!(&record[12..], &[0, 0, 0xa5, 0xa5]);
        mem.write_bytes(0x1ff8, &[0xa5; 8]).unwrap();
        for ptr in [0, 0x1ff8] {
            assert_eq!(
                reg.dispatch("ftime", [ptr, 0, 0, 0, 0, 0, 0, 0], 0, 0, 0, &mut mem),
                Some(StubOutcome::Return(u64::MAX))
            );
        }
        assert_eq!(mem.read_bytes(0x1ff8, 8).unwrap(), [0xa5; 8]);
    }

    #[test]
    fn double_sincos_stret_uses_two_fp_registers() {
        let mut reg = StubRegistry::with_builtins();
        let mut mem = GuestMemory::new();
        let mut dispatch = |radians: f64| {
            let Some(StubOutcome::ReturnRect([sin, cos, _, _])) = reg.dispatch_fp(
                "___sincos_stret",
                [2.0f64.to_bits(); 8],
                [radians.to_bits(); 8],
                0,
                0,
                0,
                [0; 31],
                &mut mem,
            ) else {
                panic!("expected Darwin double sine and cosine in d0 and d1");
            };
            (f64::from_bits(sin), f64::from_bits(cos))
        };

        let (sin, cos) = dispatch(std::f64::consts::FRAC_PI_6);
        assert!((sin - 0.5).abs() < 1e-14);
        assert!((cos - 0.866_025_403_784_438_6).abs() < 1e-14);
        let (sin, cos) = dispatch(-std::f64::consts::FRAC_PI_2);
        assert!((sin + 1.0).abs() < 1e-14 && cos.abs() < 1e-14);
        let (sin, cos) = dispatch(-0.0);
        assert_eq!((sin.to_bits(), cos), ((-0.0f64).to_bits(), 1.0));
        for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let (sin, cos) = dispatch(invalid);
            assert!(sin.is_nan() && cos.is_nan());
        }
    }

    #[test]
    fn scaling_math_uses_mixed_darwin_registers_and_checked_exponent_storage() {
        let mut reg = StubRegistry::with_builtins();
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x100);
        mem.write_bytes(0x1040, &[0xa5; 12]).unwrap();
        let mut call = |name, arg, bits| {
            reg.dispatch_fp(name, [arg; 8], [bits; 8], 0, 0, 0, [0; 31], &mut mem)
                .unwrap_or_else(|| panic!("missing Darwin math import: {name}"))
        };

        assert_eq!(
            call("_ldexp", u64::from((-6i32) as u32), 1.5f64.to_bits()),
            StubOutcome::ReturnFloat((3.0f64 / 128.0).to_bits())
        );
        assert_eq!(
            call("_ldexp", 1074, 1),
            StubOutcome::ReturnFloat(1.0f64.to_bits())
        );
        assert_eq!(
            call("_ldexp", u64::from((-1074i32) as u32), 1.0f64.to_bits()),
            StubOutcome::ReturnFloat(1)
        );
        assert_eq!(
            call("_ldexp", i32::MAX as u64, (-0.0f64).to_bits()),
            StubOutcome::ReturnFloat((-0.0f64).to_bits())
        );
        assert_eq!(
            call("_ldexp", i32::MAX as u64, (-1.0f64).to_bits()),
            StubOutcome::ReturnFloatWithErrno {
                bits: f64::NEG_INFINITY.to_bits(),
                errno: 34
            },
        );
        assert_eq!(
            call("_ldexp", u64::from(i32::MIN as u32), (-1.0f64).to_bits()),
            StubOutcome::ReturnFloatWithErrno {
                bits: (-0.0f64).to_bits(),
                errno: 34
            },
        );
        assert_eq!(
            call("_ldexpf", 128, u64::from(1f32.to_bits())),
            StubOutcome::ReturnFloatWithErrno {
                bits: u64::from(f32::INFINITY.to_bits()),
                errno: 34
            },
        );
        let StubOutcome::ReturnFloatWithErrno { bits, errno: 14 } =
            call("_frexp", 0x10fe, 2.0f64.to_bits())
        else {
            panic!("invalid exponent storage must not write or panic");
        };
        assert!(f64::from_bits(bits).is_nan());
        let min_subnormal = 1u64;
        assert_eq!(
            call("_ldexpf", 149, min_subnormal),
            StubOutcome::ReturnFloat(u64::from(1f32.to_bits()))
        );
        assert_eq!(
            call(
                "_ldexpf",
                u64::from((-149i32) as u32),
                u64::from(1f32.to_bits())
            ),
            StubOutcome::ReturnFloat(min_subnormal)
        );
        let StubOutcome::ReturnFloat(nan) = call("_ldexp", 12, f64::NAN.to_bits()) else {
            panic!("NaN should remain a float result");
        };
        assert!(f64::from_bits(nan).is_nan());
        assert_eq!(
            call("_frexp", 0x1044, (-12.0f64).to_bits()),
            StubOutcome::ReturnFloat((-0.75f64).to_bits())
        );
        assert_eq!(mem.read_u32(0x1044).unwrap(), 4);
        assert_eq!(mem.read_bytes(0x1040, 4).unwrap(), [0xa5; 4]);
        assert_eq!(mem.read_bytes(0x1048, 4).unwrap(), [0xa5; 4]);

        let args = [0x1044; 8];
        let run = |mem: &mut GuestMemory, reg: &mut StubRegistry, raw: u64| {
            reg.dispatch_fp("_frexp", args, [raw; 8], 0, 0, 0, [0; 31], mem)
        };
        assert_eq!(
            run(&mut mem, &mut reg, 1),
            Some(StubOutcome::ReturnFloat(0.5f64.to_bits()))
        );
        assert_eq!(mem.read_u32(0x1044).unwrap() as i32, -1073);
        assert_eq!(
            run(&mut mem, &mut reg, (-0.0f64).to_bits()),
            Some(StubOutcome::ReturnFloat((-0.0f64).to_bits()))
        );
        assert_eq!(mem.read_u32(0x1044).unwrap(), 0);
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

/// One line per distinct guest import the first time it is called, capped.
/// This is the cheap way to see which libc/network/crypto entry points a guest
/// really reaches (and which of them have no host implementation).
fn first_call_trace(name: &str, handled: bool) {
    use std::cell::RefCell;
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, OnceLock};
    const MAX_NAMES: usize = 1500;
    static SEEN: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    static SATURATED: AtomicBool = AtomicBool::new(false);
    thread_local! {
        static LOCAL: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
    }
    if SATURATED.load(Ordering::Relaxed) {
        return;
    }
    // Thread-local fast path: no lock and no allocation for names already seen.
    if LOCAL.with(|l| l.borrow().contains(name)) {
        return;
    }
    LOCAL.with(|l| l.borrow_mut().insert(name.to_owned()));
    let Ok(mut seen) = SEEN.get_or_init(Default::default).lock() else {
        return;
    };
    if seen.len() >= MAX_NAMES {
        SATURATED.store(true, Ordering::Relaxed);
        return;
    }
    if !seen.insert(name.to_owned()) {
        return;
    }
    drop(seen);
    eprintln!(
        "[wineglass:firstcall] {name} {}",
        if handled { "handled" } else { "NO-HANDLER" }
    );
}

/// Capped trace of every import a non-main guest thread calls, so a stalled
/// worker (HTTP pool, loaders) shows exactly where it stops.
fn worker_call_trace(name: &str, args: [u64; 8], call_site: u64, handled: bool) {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    if N.load(Ordering::Relaxed) >= 12000 {
        return;
    }
    if matches!(
        name,
        "_pthread_mutex_lock"
            | "_pthread_mutex_unlock"
            | "_usleep"
            | "_clock_gettime_nsec_np"
            | "_bzero"
            | "_memcpy"
            | "_memset"
            | "_free"
            | "_malloc"
            | "_calloc"
            | "_gettimeofday"
            | "_memchr"
            | "_cosf"
            | "___exp10f"
            | "_pthread_threadid_np"
            | "_pthread_setname_np"
            | "_fread"
            | "_fseek"
            | "_fseeko"
            | "_ftello"
            | "_feof"
    ) || name.starts_with("_semaphore_")
        || name.starts_with("_Audio")
    {
        return;
    }
    if N.fetch_add(1, Ordering::Relaxed) < 12000 {
        eprintln!(
            "[wineglass:workercall] {name} a0={:#x} a1={:#x} a2={:#x} site={call_site:#x}{}",
            args[0],
            args[1],
            args[2],
            if handled { "" } else { " NO-HANDLER" }
        );
    }
}
