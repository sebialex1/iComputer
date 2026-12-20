//! `dlopen` refusal and the `dlerror` condition, to Darwin's documented rules.
//!
//! Wineglass cannot load a Mach-O image yet, so every real `dlopen` call is a
//! refusal. Darwin documents exactly what a refusal looks like, and the
//! surrounding `dlerror` protocol is guest-visible: a game that probes for an
//! optional framework (`dlopen("libswiftCore.dylib", RTLD_NOW) != NULL` followed
//! by `dlerror()` to print the reason) sees both values. Getting them right is
//! therefore part of the ABI, not just logging:
//!
//! * "If `dlopen()` fails, it returns a null pointer, and sets an error
//!   condition which may be interrogated with `dlerror()`."
//! * "If a null pointer is passed in `path`, `dlopen()` returns a handle
//!   equivalent to `RTLD_DEFAULT`." A null path is therefore *not* a failure,
//!   and the pre-existing stub disagreed with this by returning 0 for it.
//! * "`mode` ... must contain one or more of the following values ... If
//!   neither RTLD_LAZY nor RTLD_NOW is specified, the default is RTLD_LAZY."
//!   So `mode == 0` is legal and means lazy binding, not a rejected argument.
//! * `dlerror()` "returns a null-terminated character string describing the
//!   last error that occurred on this thread ... If no such error has occurred,
//!   `dlerror()` returns a null pointer. At each call to `dlerror()`, the error
//!   indication is reset. Thus ... the second call will always return a null
//!   pointer." The condition is per-thread, and reading it consumes it.
//!
//! Neither page states any `errno` value for `dlopen`, so this module does not
//! invent one: a refusal returns a null pointer through a plain
//! [`StubOutcome::Return`], never through `ReturnWithErrno`.
//!
//! The decision layer below is deliberately free of emulator types so it can be
//! tested standalone (`// ---- standalone-core` region); [`install`] is the glue
//! that turns those decisions into guest-visible stub behaviour.

// ---- standalone-core-begin ----

/// `RTLD_LAZY`. Value confirmed by dyld's own diagnostics, which print the mode
/// the caller passed (`dlopen(<path>, 0x0001): code signature invalid`).
pub const RTLD_LAZY: i32 = 0x1;
/// `RTLD_NOW`. Value confirmed the same way (`dlopen(libeng.dylib, 2): image not
/// found` on older dyld, `..., 0x0002)` on newer).
pub const RTLD_NOW: i32 = 0x2;

/// Bound on distinct refused paths the ranked missing-API log keeps.
pub const MAX_REFUSED_PATHS: usize = 32;

/// Which `dlopen` binding mode the guest asked for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Binding {
    /// Resolve symbols on first use.
    Lazy,
    /// Resolve every symbol before returning.
    Now,
}

/// Mode decode. Darwin requires either `RTLD_LAZY` or `RTLD_NOW`, and documents
/// `RTLD_LAZY` as the default when neither bit is set, so no mode value is
/// rejected here. When both are set, `RTLD_NOW` is the stronger request and
/// wins, which is the only reading that keeps "all symbols bound now" true.
pub fn binding(mode: i32) -> Binding {
    if mode & RTLD_NOW != 0 {
        Binding::Now
    } else {
        Binding::Lazy
    }
}

/// What the emulator must do for one `dlopen` call.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Plan {
    /// Darwin documents a null `path` as a success returning an
    /// `RTLD_DEFAULT`-equivalent handle. Wineglass has no image table to mint
    /// such a handle from, so this is a reported gap, never a fabricated
    /// pointer.
    MainImageHandleRequired,
    /// The image cannot be loaded, so the call fails: return a null pointer and
    /// arm the `dlerror` condition with this message.
    Refuse { message: String },
}

/// The message Darwin's dyld produces for a load that cannot be satisfied.
///
/// Newer dyld prints `dlopen(<path>, 0x0002): tried: '<candidate>' (no such
/// file), ...`; older dyld printed `dlopen(<path>, 2): image not found`. Both
/// shapes carry the path and the caller's mode. Wineglass emits the `0x`-prefixed
/// mode, which matches current dyld, with the short `image not found` reason,
/// because the `tried:` list would require inventing a dyld search path that
/// this emulator does not model.
pub fn image_not_found(path: &str, mode: i32) -> String {
    format!("dlopen({path}, 0x{mode:04x}): image not found")
}

/// Decide one `dlopen` call. `path` is `None` for a null pointer, which is a
/// distinct documented case rather than a malformed argument.
pub fn plan(path: Option<&str>, mode: i32) -> Plan {
    match path {
        None => Plan::MainImageHandleRequired,
        Some(p) => Plan::Refuse {
            message: image_not_found(p, mode),
        },
    }
}

/// The per-thread `dlerror` condition.
///
/// Darwin resets the indication at every `dlerror()` call, so the whole state
/// is a single slot that a read consumes. Keeping the reset in the state type
/// (rather than in the reader) makes the documented "second call returns NULL"
/// property a property of the data, which is what the tests check.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ErrorState {
    pending: Option<String>,
}

impl ErrorState {
    /// Empty condition, usable in a `thread_local!` const initializer.
    pub const fn new() -> Self {
        Self { pending: None }
    }

    /// Record a new error condition, replacing any unread one. Darwin keeps only
    /// "the last error"; an older unread message is lost, as it would be.
    pub fn arm(&mut self, message: String) {
        self.pending = Some(message);
    }

    /// Read and reset, exactly as `dlerror()` does.
    pub fn take(&mut self) -> Option<String> {
        self.pending.take()
    }

    /// Whether an unread condition is outstanding.
    pub fn is_armed(&self) -> bool {
        self.pending.is_some()
    }
}

/// One refused path, kept for impact ranking.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RefusalEntry {
    pub path: String,
    pub calls: u64,
    pub main_thread_calls: u64,
    pub first_call_site: u64,
}

impl RefusalEntry {
    /// Main-thread hits weigh more: a probe sequence on the startup thread is
    /// what stalls launch.
    pub fn impact(&self) -> u64 {
        self.calls + self.main_thread_calls * 4
    }
}

/// Deduplicated, impact-ranked record of refused `dlopen` paths.
#[derive(Default)]
pub struct RefusalLog {
    entries: Vec<RefusalEntry>,
}

impl RefusalLog {
    /// Record one refusal. Returns a ranked missing-API line the first time a
    /// path is seen; repeats are counted silently so a game's probe loop cannot
    /// flood stderr.
    pub fn record(&mut self, path: &str, on_main: bool, call_site: u64) -> Option<String> {
        if let Some(entry) = self.entries.iter_mut().find(|e| e.path == path) {
            entry.calls += 1;
            if on_main {
                entry.main_thread_calls += 1;
            }
            return None;
        }
        if self.entries.len() >= MAX_REFUSED_PATHS {
            return None;
        }
        self.entries.push(RefusalEntry {
            path: path.to_string(),
            calls: 1,
            main_thread_calls: u64::from(on_main),
            first_call_site: call_site,
        });
        let ranked = self.ranked();
        let rank = ranked.iter().position(|e| e.path == path)? + 1;
        let entry = ranked[rank - 1];
        Some(format!(
            "missing API ranked #{rank}/{} [fn] dlopen({}) calls={} impact={} main={} first_site={call_site:#x}",
            ranked.len(),
            entry.path,
            entry.calls,
            entry.impact(),
            entry.main_thread_calls
        ))
    }

    /// Highest impact first; ties broken by call count then path for stable
    /// output.
    pub fn ranked(&self) -> Vec<&RefusalEntry> {
        let mut v: Vec<&RefusalEntry> = self.entries.iter().collect();
        v.sort_by(|a, b| {
            b.impact()
                .cmp(&a.impact())
                .then(b.calls.cmp(&a.calls))
                .then(a.path.cmp(&b.path))
        });
        v
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod core_tests {
    use super::*;

    #[test]
    fn mode_without_binding_bits_defaults_to_lazy() {
        // Documented: "If neither RTLD_LAZY nor RTLD_NOW is specified, the
        // default is RTLD_LAZY." Mode 0 is therefore legal, not an error.
        assert_eq!(binding(0), Binding::Lazy);
        assert_eq!(binding(RTLD_LAZY), Binding::Lazy);
        assert_eq!(plan(Some("a.dylib"), 0), {
            Plan::Refuse {
                message: "dlopen(a.dylib, 0x0000): image not found".to_string(),
            }
        });
    }

    #[test]
    fn now_binds_immediately() {
        assert_eq!(binding(RTLD_NOW), Binding::Now);
        assert_eq!(binding(RTLD_LAZY | RTLD_NOW), Binding::Now);
    }

    #[test]
    fn refusal_message_matches_the_observed_dyld_shape() {
        // dyld on macOS 12 prints the mode as 0x%04x, so RTLD_NOW (2) renders
        // as 0x0002; the same call on older dyld printed ", 2)".
        assert_eq!(
            image_not_found("libeng.dylib", RTLD_NOW),
            "dlopen(libeng.dylib, 0x0002): image not found"
        );
        assert_eq!(
            image_not_found("CoreFoundation.framework/CoreFoundation", 0),
            "dlopen(CoreFoundation.framework/CoreFoundation, 0x0000): image not found"
        );
        assert_eq!(
            image_not_found("/usr/lib/libobjc.A.dylib", RTLD_LAZY),
            "dlopen(/usr/lib/libobjc.A.dylib, 0x0001): image not found"
        );
    }

    #[test]
    fn null_path_is_not_a_failure() {
        // Documented: a null path returns an RTLD_DEFAULT-equivalent handle, so
        // it must never be modelled as a refusal with a dlerror message.
        assert_eq!(plan(None, RTLD_NOW), Plan::MainImageHandleRequired);
        let mut state = ErrorState::default();
        if let Plan::MainImageHandleRequired = plan(None, RTLD_NOW) {
            // nothing to arm
        } else {
            state.arm("unexpected".to_string());
        }
        assert!(!state.is_armed());
        assert_eq!(state.take(), None);
    }

    #[test]
    fn path_refusal_arms_the_condition_with_the_dyld_message() {
        let mut state = ErrorState::default();
        match plan(Some("libswiftCore.dylib"), RTLD_NOW) {
            Plan::Refuse { message } => state.arm(message),
            Plan::MainImageHandleRequired => panic!("a real path cannot succeed without a loader"),
        }
        assert!(state.is_armed());
        assert_eq!(
            state.take().as_deref(),
            Some("dlopen(libswiftCore.dylib, 0x0002): image not found")
        );
    }

    #[test]
    fn reading_the_condition_resets_it() {
        // Documented: "the second call will always return a null pointer."
        let mut state = ErrorState::default();
        state.arm("first".to_string());
        assert_eq!(state.take().as_deref(), Some("first"));
        assert_eq!(state.take(), None);
        assert_eq!(state.take(), None);
    }

    #[test]
    fn a_new_error_replaces_an_unread_one() {
        let mut state = ErrorState::default();
        state.arm("old".to_string());
        state.arm("new".to_string());
        assert_eq!(state.take().as_deref(), Some("new"));
        assert_eq!(state.take(), None);
    }

    #[test]
    fn refusal_log_ranks_by_impact_and_dedupes() {
        let mut log = RefusalLog::default();
        let first = log
            .record("liba.dylib", false, 0x1000)
            .expect("first sighting logs");
        assert!(first.contains("missing API ranked #1/1 [fn] dlopen(liba.dylib)"));
        assert!(first.contains("calls=1 impact=1 main=0 first_site=0x1000"));
        // A repeat is counted, not logged again.
        assert_eq!(log.record("liba.dylib", false, 0x1000), None);
        assert_eq!(log.record("liba.dylib", true, 0x1000), None);
        assert_eq!(log.len(), 1);
        // Impact = calls + 4 * main_thread_calls = 3 + 4 = 7.
        assert_eq!(log.ranked()[0].impact(), 7);
    }

    #[test]
    fn a_main_thread_refusal_outranks_a_busier_background_one() {
        let mut log = RefusalLog::default();
        for _ in 0..3 {
            log.record("bg.dylib", false, 0x2000);
        }
        log.record("ui.dylib", true, 0x3000);
        let ranked = log.ranked();
        // bg: 3 + 0 = 3; ui: 1 + 4 = 5.
        assert_eq!(ranked[0].path, "ui.dylib");
        assert_eq!(ranked[0].impact(), 5);
        assert_eq!(ranked[1].path, "bg.dylib");
        assert_eq!(ranked[1].impact(), 3);
    }

    #[test]
    fn ranked_output_is_stable_for_equal_impact() {
        let mut log = RefusalLog::default();
        log.record("zeta.dylib", false, 1);
        log.record("alpha.dylib", false, 2);
        let ranked = log.ranked();
        assert_eq!(ranked[0].path, "alpha.dylib");
        assert_eq!(ranked[1].path, "zeta.dylib");
    }

    #[test]
    fn the_ranked_log_is_bounded() {
        let mut log = RefusalLog::default();
        for i in 0..MAX_REFUSED_PATHS + 8 {
            log.record(&format!("lib{i}.dylib"), false, i as u64);
        }
        assert_eq!(log.len(), MAX_REFUSED_PATHS);
        // The overflow path is not admitted, and neither is a later repeat.
        assert_eq!(log.record("lib999.dylib", false, 0), None);
    }

    #[test]
    fn a_first_sighting_reports_its_rank_against_known_paths() {
        let mut log = RefusalLog::default();
        log.record("bg.dylib", false, 1);
        log.record("bg.dylib", false, 1);
        let line = log.record("ui.dylib", true, 2).expect("new path logs");
        // ui: 1 + 4 = 5 beats bg: 2, so the newcomer takes rank 1 of 2.
        assert!(line.contains("ranked #1/2"), "{line}");
    }
}

// ---- standalone-core-end ----

use super::{stub_handler, GuestMemory, StubArgs, StubOutcome, StubRegistry};

/// Largest `dlerror` string handed to the guest, NUL included.
const DLERROR_SLOT: u64 = 512;

std::thread_local! {
    /// Darwin keeps the error indication per thread.
    static DL_ERROR: std::cell::RefCell<ErrorState> =
        const { std::cell::RefCell::new(ErrorState::new()) };
}

/// Reusable guest buffer for `dlerror` strings. The message is overwritten on
/// every call, which is safe because Darwin's contract invalidates the previous
/// pointer: each `dlerror()` call resets the indication, and the pointer is only
/// valid until the next libc call.
#[derive(Default)]
struct MessageArena {
    base: Option<u64>,
}

impl MessageArena {
    fn store(&mut self, mem: &mut GuestMemory, text: &str) -> Option<u64> {
        let len = u64::try_from(text.len()).ok()?;
        if len + 1 > DLERROR_SLOT {
            return None;
        }
        let base = match self.base.filter(|&p| mem.is_mapped(p, DLERROR_SLOT)) {
            Some(base) => base,
            None => {
                let base = mem.allocate_scratch(DLERROR_SLOT)?;
                self.base = Some(base);
                base
            }
        };
        let mut bytes = vec![0u8; text.len() + 1];
        bytes
            .get_mut(..text.len())?
            .copy_from_slice(text.as_bytes());
        mem.write_bytes(base, &bytes).ok()?;
        Some(base)
    }
}

/// Register `dlopen` and `dlerror` with Darwin's documented refusal semantics.
///
/// Replaces the inline registrations that returned a bare 0 from both functions:
/// that made `dlopen(NULL)` a silent failure (documented as success) and left
/// `dlerror()` permanently NULL even after a failed `dlopen` (documented to
/// report the reason).
pub(super) fn install(reg: &mut StubRegistry) {
    let mut refusals = RefusalLog::default();
    reg.register(
        "dlopen",
        stub_handler(move |a: &StubArgs, mem: &mut GuestMemory, _o| {
            let mode = a.args[1] as i32;
            if a.args[0] == 0 {
                // Documented success we cannot honour: report the gap rather
                // than hand the guest a pointer to nothing.
                eprintln!(
                    "missing API [fn] dlopen(NULL, 0x{mode:04x}) must return an RTLD_DEFAULT-equivalent handle; no image table exists yet, refusing instead of fabricating one"
                );
                return StubOutcome::Return(0);
            }
            let path = match mem.read_cstring(a.args[0], 1024) {
                Ok(path) => path,
                Err(_) => {
                    let message = format!(
                        "dlopen(0x{:x}, 0x{mode:04x}): image not found",
                        a.args[0]
                    );
                    eprintln!(
                        "[wineglass:dlopen] unreadable path pointer 0x{:x}; arming dlerror",
                        a.args[0]
                    );
                    DL_ERROR.with(|e| e.borrow_mut().arm(message));
                    return StubOutcome::Return(0);
                }
            };
            match plan(Some(&path), mode) {
                Plan::Refuse { message } => {
                    DL_ERROR.with(|e| e.borrow_mut().arm(message));
                    if let Some(line) = refusals.record(&path, a.on_main_thread, a.call_site) {
                        eprintln!("{line}");
                    }
                }
                Plan::MainImageHandleRequired => {}
            }
            StubOutcome::Return(0)
        }),
    );
    let mut arena = MessageArena::default();
    reg.register(
        "dlerror",
        stub_handler(move |_a: &StubArgs, mem: &mut GuestMemory, _o| {
            let Some(message) = DL_ERROR.with(|e| e.borrow_mut().take()) else {
                return StubOutcome::Return(0);
            };
            match arena.store(mem, &message) {
                Some(addr) => StubOutcome::Return(addr),
                None => {
                    eprintln!(
                        "[wineglass:dlerror] could not place a {}-byte message in guest memory; returning NULL",
                        message.len()
                    );
                    StubOutcome::Return(0)
                }
            }
        }),
    );
}
