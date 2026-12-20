//! Recording refusal path for the AVFAudio capture surface.
//!
//! This runtime has no audio capture backend: `audio_bridge` installs an
//! output-only provider and never opens an endpoint, and `audio_session` only
//! accepts output-only categories. Guests still probe the capture API, so every
//! documented entry point that would obtain audio input has to answer with the
//! documented "you may not record" result rather than fabricate a recorder that
//! would capture silence or hang waiting for a permission callback.
//!
//! What is answered here, all with documented return types:
//!
//! - `-[AVAudioSession recordPermission]` -> `AVAudioSessionRecordPermissionDenied`
//! - `-[AVAudioSession isInputAvailable]` -> `NO`
//! - `-[AVAudioSession inputIsAvailable]` -> `NO` (pre-iOS 8 spelling)
//! - `-[AVAudioSession availableInputs]` -> `nil` (no input ports exist)
//! - `-[AVAudioSession requestRecordPermission:]` -> the block is invoked once
//!   with `granted = NO`, as iOS does when permission is already denied
//! - `-[AVAudioSession setPreferredInput:error:]` -> `NO` plus an `NSError`
//! - `-[AVAudioRecorder initWithURL:settings:error:]` and
//!   `initWithURL:format:error:` -> `nil` plus an `NSError`, which is the
//!   documented failure result of that initializer
//! - `-[AVAudioRecorder prepareToRecord]`, `record` -> `NO`
//! - `-[AVAudioRecorder recording]`, `isRecording` -> `NO`
//! - `+[AVAudioApplication recordPermission]` -> denied
//! - `+[AVAudioApplication requestRecordPermission:]` -> block invoked with `NO`
//!
//! Policy note, stated plainly because it is a choice and not a measurement:
//! the runtime cannot display the system microphone prompt, so the session
//! reports `denied` rather than `undetermined`. `denied` is the documented state
//! whose meaning ("recording is not permitted for this app") the refusal
//! actually enforces, and it stops guests from re-prompting forever. Every
//! refusal emits one line naming the reason so the substitution is visible.
//!
//! Nothing here claims to have measured audio: no capture stream is ever opened,
//! so there are no xruns to count and no input latency or buffer depth to
//! report. The counters below measure the refusal path itself.

#![allow(dead_code)]

use super::{FrameworkState, GuestMemory, StubOutcome};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use wineglass_objc::missing::MissingApiLog;
use wineglass_objc::ObjcRuntime;
use wineglass_runtime::stubs::StubArgs;

/// `AVAudioSessionRecordPermission` from `AVAudioSession.h`: an `NS_OPTIONS`
/// `NSUInteger` whose members are four-character codes.
pub(super) const RECORD_PERMISSION_UNDETERMINED: u64 = 0x756e_6474; // 'undt'
pub(super) const RECORD_PERMISSION_DENIED: u64 = 0x6465_6e79; // 'deny'
pub(super) const RECORD_PERMISSION_GRANTED: u64 = 0x6772_6e74; // 'grnt'

/// Offset of the `invoke` field inside a Clang block literal
/// (`struct Block_layout`: isa, flags, reserved, invoke).
pub(super) const BLOCK_INVOKE_OFFSET: u64 = 24;

/// Ranked missing-API entries echoed per first sighting.
const MISSING_SUMMARY_TOP: usize = 4;

const SESSION_CLASS: &str = "AVAudioSession";
const RECORDER_CLASS: &str = "AVAudioRecorder";
const APPLICATION_CLASS: &str = "AVAudioApplication";

/// The capture capability of the runtime. Only the empty capability exists
/// today; keeping it an enum makes the model honest about what it encodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CaptureBackend {
    /// No input endpoint is opened; nothing can be captured.
    None,
}

impl CaptureBackend {
    /// The capability the shipping runtime actually has.
    pub(super) const CURRENT: Self = Self::None;

    /// Documented `recordPermission` for this capability.
    pub(super) fn record_permission(self) -> u64 {
        match self {
            Self::None => RECORD_PERMISSION_DENIED,
        }
    }

    /// Documented `isInputAvailable` for this capability.
    pub(super) fn input_available(self) -> bool {
        match self {
            Self::None => false,
        }
    }

    /// What a record-permission callback receives.
    pub(super) fn grants_permission(self) -> bool {
        match self {
            Self::None => false,
        }
    }

    /// How many `AVAudioSessionPortDescription` inputs exist.
    pub(super) fn available_input_count(self) -> usize {
        match self {
            Self::None => 0,
        }
    }
}

/// Why a capture request was refused. The code is this runtime's own
/// four-character OSStatus-style code (the same convention `audio_session` uses
/// for `!pla` and `!cat`), not an Apple constant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Reason {
    NoCaptureBackend,
}

impl Reason {
    pub(super) fn code(self) -> i64 {
        match self {
            Self::NoCaptureBackend => i64::from(u32::from_be_bytes(*b"!cap")),
        }
    }

    pub(super) fn message(self) -> &'static str {
        match self {
            Self::NoCaptureBackend => {
                "Audio recording is unavailable: this runtime has no audio input path."
            }
        }
    }

    /// Stable label used in the refusal log line.
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::NoCaptureBackend => "no-capture-backend",
        }
    }
}

/// A guest attempt to obtain audio input. Each surface is logged once, ranked
/// through the shared missing-API log so the summary counts stay truthful.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Attempt {
    /// `-[AVAudioSession requestRecordPermission:]`
    SessionPermissionRequest,
    /// `+[AVAudioApplication requestRecordPermission:]`
    ApplicationPermissionRequest,
    /// `-[AVAudioRecorder initWithURL:settings:error:]`
    RecorderCreate,
    /// `-[AVAudioRecorder prepareToRecord]`
    RecorderPrepare,
    /// `-[AVAudioRecorder record]`
    RecorderStart,
    /// `-[AVAudioSession availableInputs]`
    InputRoutes,
    /// `-[AVAudioSession setPreferredInput:error:]`
    PreferredInput,
}

impl Attempt {
    fn index(self) -> usize {
        match self {
            Self::SessionPermissionRequest => 0,
            Self::ApplicationPermissionRequest => 1,
            Self::RecorderCreate => 2,
            Self::RecorderPrepare => 3,
            Self::RecorderStart => 4,
            Self::InputRoutes => 5,
            Self::PreferredInput => 6,
        }
    }

    pub(super) fn selector(self) -> &'static str {
        match self {
            Self::SessionPermissionRequest | Self::ApplicationPermissionRequest => {
                "requestRecordPermission:"
            }
            Self::RecorderCreate => "initWithURL:settings:error:",
            Self::RecorderPrepare => "prepareToRecord",
            Self::RecorderStart => "record",
            Self::InputRoutes => "availableInputs",
            Self::PreferredInput => "setPreferredInput:error:",
        }
    }
}

static LOGGED: [AtomicBool; 7] = [
    AtomicBool::new(false),
    AtomicBool::new(false),
    AtomicBool::new(false),
    AtomicBool::new(false),
    AtomicBool::new(false),
    AtomicBool::new(false),
    AtomicBool::new(false),
];

static REFUSALS: AtomicU64 = AtomicU64::new(0);
static PERMISSION_QUERIES: AtomicU64 = AtomicU64::new(0);
static GRANTED_CALLBACKS: AtomicU64 = AtomicU64::new(0);
static CAPTURED_FRAMES: AtomicU64 = AtomicU64::new(0);
static ERROR_OBJECT: AtomicU64 = AtomicU64::new(0);
static ERROR_DOMAIN: AtomicU64 = AtomicU64::new(0);

/// Snapshot of the refusal path counters, for tests and for any caller that
/// wants to publish measured behaviour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct RecordingStats {
    pub(super) refusals: u64,
    pub(super) permission_queries: u64,
    pub(super) granted_callbacks: u64,
    pub(super) captured_frames: u64,
}

pub(super) fn stats() -> RecordingStats {
    RecordingStats {
        refusals: REFUSALS.load(Ordering::Relaxed),
        permission_queries: PERMISSION_QUERIES.load(Ordering::Relaxed),
        granted_callbacks: GRANTED_CALLBACKS.load(Ordering::Relaxed),
        captured_frames: CAPTURED_FRAMES.load(Ordering::Relaxed),
    }
}

fn missing_log() -> &'static Mutex<MissingApiLog> {
    static LOG: OnceLock<Mutex<MissingApiLog>> = OnceLock::new();
    LOG.get_or_init(|| Mutex::new(MissingApiLog::new()))
}

/// The ranked missing-API summary, for tests and diagnostics.
pub(super) fn missing_summary(top: usize) -> String {
    let log = missing_log().lock().unwrap_or_else(|p| p.into_inner());
    log.summary(top)
}

/// Records the refused selector in the shared ranked missing-API log and, on
/// first sighting, emits the ranked line the runtime uses everywhere else.
fn note_missing(class: &str, sel: &str, is_class_method: bool, a: &StubArgs) -> bool {
    let mut log = missing_log().lock().unwrap_or_else(|p| p.into_inner());
    let first = log.record_selector(
        Some(class),
        sel,
        is_class_method,
        a.on_main_thread,
        a.call_site,
    );
    if first {
        let summary = log.summary(MISSING_SUMMARY_TOP).replace('\n', " | ");
        eprintln!("[wineglass:missing-api] {summary}");
    }
    first
}

/// Counts one refused capture attempt and, on first sighting of that surface,
/// emits the reason. The line deliberately carries the measured refusal
/// counters instead of any fabricated audio figures.
fn note_refusal(attempt: Attempt, class: &str, is_class_method: bool, a: &StubArgs) {
    note_missing(class, attempt.selector(), is_class_method, a);
    let first = !LOGGED[attempt.index()].swap(true, Ordering::Relaxed);
    let refusals = REFUSALS.fetch_add(1, Ordering::Relaxed) + 1;
    if first {
        let stats = stats();
        eprintln!(
            "[wineglass:audio] recording refused reason={} surface={} selector={} permission=deny input_available=0 captured_frames={} refusals={} permission_queries={} granted_callbacks={}",
            Reason::NoCaptureBackend.label(),
            class,
            attempt.selector(),
            stats.captured_frames,
            refusals,
            stats.permission_queries,
            stats.granted_callbacks,
        );
    }
}

/// Lazily builds the one `NSError` object that carries this refusal, so repeated
/// failures share a single guest object the way `audio_session` shares its own.
fn refusal_error(g: &mut FrameworkState) -> u64 {
    let cached = ERROR_OBJECT.load(Ordering::Relaxed);
    // The cache is only meaningful while the state that owns the object is
    // alive: a re-created framework state has a fresh object table, so a stale
    // handle must not be handed back.
    if cached != 0 && g.errors.contains_key(&cached) {
        return cached;
    }
    let reason = Reason::NoCaptureBackend;
    let id = g.objc.alloc_object("NSError");
    g.errors
        .insert(id, (reason.code(), reason.message().to_owned()));
    ERROR_OBJECT.store(id, Ordering::Relaxed);
    id
}

fn error_domain(g: &mut FrameworkState) -> u64 {
    let cached = ERROR_DOMAIN.load(Ordering::Relaxed);
    if cached != 0 && g.objc.object_class(cached).is_some() {
        return cached;
    }
    let id = g.ns_string("NSOSStatusErrorDomain".to_owned());
    ERROR_DOMAIN.store(id, Ordering::Relaxed);
    id
}

/// Writes the refusal `NSError` through the guest's out-parameter, following the
/// usual `NSError**` rule: only a mapped pointer gets written.
fn fail(g: &mut FrameworkState, mem: &mut GuestMemory, out_param: u64) -> u64 {
    if out_param != 0 && mem.is_mapped(out_param, 8) {
        let object = refusal_error(g);
        let _ = mem.write_u64(out_param, object);
    }
    0
}

/// Delivers `granted` to a `void (^)(BOOL)` permission block by tail-calling its
/// invoke pointer with the block in x0 and the BOOL in x1. A null block or a
/// block without an invoke pointer cannot be called; that path is reported
/// instead of silently dropping the callback.
fn invoke_permission_block(
    attempt: Attempt,
    class: &str,
    is_class_method: bool,
    block: u64,
    granted: bool,
    a: &StubArgs,
    mem: &GuestMemory,
) -> StubOutcome {
    if block != 0 {
        if let Some(invoke) = mem.read_u64(block.wrapping_add(BLOCK_INVOKE_OFFSET)) {
            if invoke != 0 {
                if granted {
                    GRANTED_CALLBACKS.fetch_add(1, Ordering::Relaxed);
                }
                let flag = if granted { 1 } else { 0 };
                return StubOutcome::CallGuestWithArgs(invoke, [block, flag, 0, 0, 0, 0, 0, 0]);
            }
        }
    }
    note_missing(class, attempt.selector(), is_class_method, a);
    note_missing(
        class,
        "requestRecordPermission: block without invoke",
        is_class_method,
        a,
    );
    StubOutcome::Return(0)
}

/// `+[AVAudioApplication ...]`, the iOS 17 replacement for the deprecated
/// session permission API. Same refusal, same callback contract.
pub(super) fn class_message(
    _g: &mut FrameworkState,
    class: &str,
    name: &str,
    a: &StubArgs,
    mem: &mut GuestMemory,
) -> Option<StubOutcome> {
    if class != APPLICATION_CLASS {
        return None;
    }
    match name {
        "recordPermission" => {
            PERMISSION_QUERIES.fetch_add(1, Ordering::Relaxed);
            Some(StubOutcome::Return(
                CaptureBackend::CURRENT.record_permission(),
            ))
        }
        "requestRecordPermission:" => {
            note_refusal(Attempt::ApplicationPermissionRequest, class, true, a);
            let granted = CaptureBackend::CURRENT.grants_permission();
            Some(invoke_permission_block(
                Attempt::ApplicationPermissionRequest,
                class,
                true,
                a.args[2],
                granted,
                a,
                mem,
            ))
        }
        _ => None,
    }
}

/// Instance-side capture selectors for `AVAudioSession` and `AVAudioRecorder`.
pub(super) fn instance_message(
    g: &mut FrameworkState,
    receiver: u64,
    name: &str,
    a: &StubArgs,
    mem: &mut GuestMemory,
) -> Option<StubOutcome> {
    if name == "domain" {
        let cached = ERROR_OBJECT.load(Ordering::Relaxed);
        if cached != 0 && cached == receiver && g.errors.contains_key(&receiver) {
            return Some(StubOutcome::Return(error_domain(g)));
        }
        return None;
    }
    let class = g.objc.object_class(receiver).map(str::to_owned);
    let class = class.as_deref()?;
    match (class, name) {
        (SESSION_CLASS, "recordPermission") => {
            PERMISSION_QUERIES.fetch_add(1, Ordering::Relaxed);
            Some(StubOutcome::Return(
                CaptureBackend::CURRENT.record_permission(),
            ))
        }
        (SESSION_CLASS, "isInputAvailable") | (SESSION_CLASS, "inputIsAvailable") => {
            let available = if CaptureBackend::CURRENT.input_available() {
                1
            } else {
                0
            };
            Some(StubOutcome::Return(available))
        }
        (SESSION_CLASS, "availableInputs") => {
            note_refusal(Attempt::InputRoutes, class, false, a);
            // Documented as an array of ports. With no input path there are no
            // ports, and nil is the shape guests already guard against
            // (`session.availableInputs ?? []`). An already-populated port
            // array is not modelled, so any non-empty capability falls through
            // to the generic path instead of inventing one.
            if CaptureBackend::CURRENT.available_input_count() == 0 {
                Some(StubOutcome::Return(0))
            } else {
                None
            }
        }
        (SESSION_CLASS, "requestRecordPermission:") => {
            note_refusal(Attempt::SessionPermissionRequest, class, false, a);
            let granted = CaptureBackend::CURRENT.grants_permission();
            Some(invoke_permission_block(
                Attempt::SessionPermissionRequest,
                class,
                false,
                a.args[2],
                granted,
                a,
                mem,
            ))
        }
        (SESSION_CLASS, "setPreferredInput:error:") => {
            note_refusal(Attempt::PreferredInput, class, false, a);
            let code = fail(g, mem, a.args[3]);
            Some(StubOutcome::Return(code))
        }
        (RECORDER_CLASS, "initWithURL:settings:error:")
        | (RECORDER_CLASS, "initWithURL:format:error:") => {
            note_refusal(Attempt::RecorderCreate, class, false, a);
            let nil = fail(g, mem, a.args[4]);
            Some(StubOutcome::Return(nil))
        }
        (RECORDER_CLASS, "prepareToRecord") => {
            note_refusal(Attempt::RecorderPrepare, class, false, a);
            Some(StubOutcome::Return(0))
        }
        (RECORDER_CLASS, "record") => {
            note_refusal(Attempt::RecorderStart, class, false, a);
            Some(StubOutcome::Return(0))
        }
        (RECORDER_CLASS, "recording") | (RECORDER_CLASS, "isRecording") => {
            Some(StubOutcome::Return(0))
        }
        _ => None,
    }
}
