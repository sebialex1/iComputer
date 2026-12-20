//! Output-only AVAudioSession control model.
//!
//! Report the guest's virtual route, not a measured host audio device. A
//! session preference or activation does not open a device, start a render
//! pump, promise host capabilities, or enable any input.

use super::{mask48, FrameworkState, GuestMemory, StubOutcome};
use wineglass_objc::ObjcRuntime;
use wineglass_runtime::stubs::StubArgs;

const CLASS: &str = "AVAudioSession";
const CATEGORY_PREFIX: &str = "AVAudioSessionCategory";
const SELECTORS: &[&str] = &[
    "sharedInstance",
    "setCategory:error:",
    "setPreferredSampleRate:error:",
    "setPreferredIOBufferDuration:error:",
    "setActive:error:",
    "sampleRate",
    "outputNumberOfChannels",
    "IOBufferDuration",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Category {
    Ambient,
    SoloAmbient,
    Playback,
    Record,
    PlayAndRecord,
    MultiRoute,
    AudioProcessing,
}

impl Category {
    fn from_name(name: &str) -> Option<Self> {
        match name.strip_prefix(CATEGORY_PREFIX)? {
            "Ambient" => Some(Self::Ambient),
            "SoloAmbient" => Some(Self::SoloAmbient),
            "Playback" => Some(Self::Playback),
            "Record" => Some(Self::Record),
            "PlayAndRecord" => Some(Self::PlayAndRecord),
            "MultiRoute" => Some(Self::MultiRoute),
            "AudioProcessing" => Some(Self::AudioProcessing),
            _ => None,
        }
    }

    fn output_only(self) -> bool {
        matches!(self, Self::Ambient | Self::SoloAmbient | Self::Playback)
    }

    /// The `AVAudioSessionCategory*` symbol this enum came from, so the output
    /// stage applies the same switch rule the session reports.
    fn symbol(self) -> &'static str {
        match self {
            Self::Ambient => "AVAudioSessionCategoryAmbient",
            Self::SoloAmbient => "AVAudioSessionCategorySoloAmbient",
            Self::Playback => "AVAudioSessionCategoryPlayback",
            Self::Record => "AVAudioSessionCategoryRecord",
            Self::PlayAndRecord => "AVAudioSessionCategoryPlayAndRecord",
            Self::MultiRoute => "AVAudioSessionCategoryMultiRoute",
            Self::AudioProcessing => "AVAudioSessionCategoryAudioProcessing",
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct AudioSession {
    available: bool,
    instance: Option<u64>,
    pub(super) active: bool,
    category: Category,
    pub(super) preferred_sample_rate: Option<f64>,
    pub(super) preferred_io_buffer_duration: Option<f64>,
    virtual_rate: u32,
    virtual_channels: u16,
    virtual_frames: u32,
    errors: [Option<u64>; 5],
    error_domain: Option<u64>,
}

impl Default for AudioSession {
    fn default() -> Self {
        Self {
            available: false,
            instance: None,
            active: false,
            category: Category::SoloAmbient,
            preferred_sample_rate: None,
            preferred_io_buffer_duration: None,
            virtual_rate: 44_100,
            virtual_channels: 2,
            virtual_frames: 256,
            errors: [None; 5],
            error_domain: None,
        }
    }
}

impl AudioSession {
    pub(super) fn set_available(&mut self, available: bool) {
        self.available = available;
        if !available {
            self.active = false;
        }
    }

    /// The bridge may supply its actual guest-side render configuration. This
    /// does not change the device or treat AVAudioSession preferences as facts.
    pub(super) fn set_virtual_output(&mut self, rate: u32, channels: u16, frames: u32) -> bool {
        if !(8_000..=192_000).contains(&rate)
            || !(1..=2).contains(&channels)
            || !(1..=4096).contains(&frames)
        {
            return false;
        }
        self.virtual_rate = rate;
        self.virtual_channels = channels;
        self.virtual_frames = frames;
        true
    }

    /// The guest-facing route this session reports, `(rate, channels, frames)`.
    pub(super) fn route(&self) -> (u32, u16, u32) {
        (
            self.virtual_rate,
            self.virtual_channels,
            self.virtual_frames,
        )
    }
}

pub(super) fn register_class(objc: &mut ObjcRuntime) {
    objc.register_class(
        CLASS,
        Some("NSObject"),
        SELECTORS.iter().map(|name| (*name).to_owned()).collect(),
    );
}

/// Materialize imported NSString* globals the first time the session is used.
/// Loader import slots are guest addresses; only exact category data symbols
/// with an empty, mapped storage cell are updated. The strings are modeled
/// Foundation objects and are not executable stubs.
pub(super) fn materialize_category_symbols(
    g: &mut FrameworkState,
    names: &std::collections::HashMap<u64, String>,
    mem: &mut GuestMemory,
) {
    for (&addr, symbol) in names {
        let name = symbol.strip_prefix('_').unwrap_or(symbol);
        if Category::from_name(name).is_some() && addr != 0 && mem.read_u64(addr).ok() == Some(0) {
            let object = g.ns_string(name.to_owned());
            let _ = mem.write_u64(addr, object);
        }
    }
}

pub(super) fn class_message(
    g: &mut FrameworkState,
    class: &str,
    name: &str,
    a: &StubArgs,
    mem: &mut GuestMemory,
) -> Option<StubOutcome> {
    if class != CLASS || name != "sharedInstance" {
        return None;
    }
    if !g.audio_session.available {
        return Some(StubOutcome::Return(0));
    }
    let instance = match g.audio_session.instance {
        Some(id) => id,
        None => {
            materialize_category_symbols(g, &a.addr_names, mem);
            let id = g.objc.alloc_object(CLASS);
            g.audio_session.instance = Some(id);
            id
        }
    };
    Some(StubOutcome::Return(instance))
}

fn category_from_argument(g: &FrameworkState, mem: &GuestMemory, a: &StubArgs) -> Option<Category> {
    let value = mask48(a.args[2]);
    if value == 0 {
        return None;
    }
    if let Some(text) = g.get_string(value) {
        return Category::from_name(text);
    }
    // A loader import token may be passed without an extra dereference.
    if let Some(symbol) = a.addr_names.get(&value) {
        return Category::from_name(symbol.strip_prefix('_').unwrap_or(symbol));
    }
    // Guest CFString literal: a character pointer and byte length at +16/+24.
    let chars = mask48(mem.read_u64(value.checked_add(16)?).ok()?);
    let len = mem.read_u64(value.checked_add(24)?).ok()?;
    if chars == 0 || !(1..=64).contains(&len) {
        return None;
    }
    let data = mem.read_bytes(chars, len as usize).ok()?;
    Category::from_name(std::str::from_utf8(&data).ok()?)
}

#[derive(Clone, Copy)]
enum Failure {
    Unavailable,
    UnsupportedCategory,
    InvalidCategory,
    InvalidSampleRate,
    InvalidBufferDuration,
}

fn fail(
    g: &mut FrameworkState,
    mem: &mut GuestMemory,
    error: u64,
    failure: Failure,
) -> StubOutcome {
    if error != 0 && mem.is_mapped(error, 8) {
        let i = failure as usize;
        let object = match g.audio_session.errors[i] {
            Some(id) => id,
            None => {
                let (code, message) = match failure {
                    Failure::Unavailable => (
                        i64::from(u32::from_be_bytes(*b"!pla")),
                        "The virtual audio output route is not enabled.",
                    ),
                    Failure::UnsupportedCategory => (
                        i64::from(u32::from_be_bytes(*b"!cat")),
                        "Only output-only audio-session categories are supported.",
                    ),
                    Failure::InvalidCategory => (-50, "Unrecognized audio-session category."),
                    Failure::InvalidSampleRate => (-50, "Unsupported preferred sample rate."),
                    Failure::InvalidBufferDuration => {
                        (-50, "Unsupported preferred I/O buffer duration.")
                    }
                };
                let id = g.objc.alloc_object("NSError");
                g.errors.insert(id, (code, message.to_owned()));
                g.audio_session.errors[i] = Some(id);
                id
            }
        };
        let _ = mem.write_u64(error, object);
    }
    StubOutcome::Return(0)
}

pub(super) fn instance_message(
    g: &mut FrameworkState,
    object: u64,
    name: &str,
    a: &StubArgs,
    mem: &mut GuestMemory,
) -> Option<StubOutcome> {
    if name == "domain" && g.audio_session.errors.contains(&Some(object)) {
        let domain = match g.audio_session.error_domain {
            Some(id) => id,
            None => {
                let id = g.ns_string("NSOSStatusErrorDomain".to_owned());
                g.audio_session.error_domain = Some(id);
                id
            }
        };
        return Some(StubOutcome::Return(domain));
    }
    if g.audio_session.instance != Some(object) {
        return None;
    }
    let available = g.audio_session.available;
    match name {
        "sampleRate" => {
            let rate = if available {
                f64::from(g.audio_session.virtual_rate)
            } else {
                0.0
            };
            return Some(StubOutcome::ReturnFloat(rate.to_bits()));
        }
        "outputNumberOfChannels" => {
            let channels = if available {
                g.audio_session.virtual_channels
            } else {
                0
            };
            return Some(StubOutcome::Return(u64::from(channels)));
        }
        "IOBufferDuration" => {
            let duration = if available {
                f64::from(g.audio_session.virtual_frames) / f64::from(g.audio_session.virtual_rate)
            } else {
                0.0
            };
            return Some(StubOutcome::ReturnFloat(duration.to_bits()));
        }
        "outputVolume" => return Some(crate::audio_audio_volume_control::session_output_volume(g)),
        "inputLatency" => {
            return Some(crate::audio_audio_latency_reporting::session_input_latency(
                g,
            ))
        }
        "outputLatency" => {
            return Some(crate::audio_audio_latency_reporting::session_output_latency(g))
        }
        "isOutputMuted" => {
            return Some(crate::audio_mute_switch_behaviour::session_is_output_muted(
                g,
            ))
        }
        _ => {}
    }

    match name {
        "setOutputVolume:" => {
            return Some(crate::audio_audio_volume_control::session_set_output_volume(g))
        }
        "setOutputMuted:" => {
            let muted = a.args[2] as u8 != 0;
            let result = crate::audio_mute_switch_behaviour::session_set_output_muted(g, muted);
            if let Some(line) = crate::audio_mute_switch_behaviour::session_gate_line(g) {
                eprintln!("{line}");
            }
            return Some(result);
        }
        _ => {}
    }

    let error = match name {
        "setCategory:error:" | "setActive:error:" => a.args[3],
        // AAPCS64: the double is d0, leaving the NSError** in x2.
        "setPreferredSampleRate:error:" | "setPreferredIOBufferDuration:error:" => a.args[2],
        _ => return None,
    };
    if error != 0 && !mem.is_mapped(error, 8) {
        return Some(StubOutcome::Return(0));
    }
    if !available {
        return Some(fail(g, mem, error, Failure::Unavailable));
    }

    match name {
        "setCategory:error:" => {
            let Some(category) = category_from_argument(g, mem, a) else {
                return Some(fail(g, mem, error, Failure::InvalidCategory));
            };
            if !category.output_only() {
                return Some(fail(g, mem, error, Failure::UnsupportedCategory));
            }
            g.audio_session.category = category;
            crate::audio_mute_switch_behaviour::session_set_category(g, category.symbol());
            if let Some(line) = crate::audio_mute_switch_behaviour::session_gate_line(g) {
                eprintln!("{line}");
            }
        }
        "setActive:error:" => g.audio_session.active = a.args[2] as u8 != 0,
        "setPreferredSampleRate:error:" => {
            let requested = f64::from_bits(a.fp[0]);
            if !(8_000.0..=192_000.0).contains(&requested) || requested.fract() != 0.0 {
                return Some(fail(g, mem, error, Failure::InvalidSampleRate));
            }
            g.audio_session.preferred_sample_rate = Some(requested);
        }
        "setPreferredIOBufferDuration:error:" => {
            let requested = f64::from_bits(a.fp[0]);
            if !(0.0..=0.1).contains(&requested) || requested == 0.0 {
                return Some(fail(g, mem, error, Failure::InvalidBufferDuration));
            }
            g.audio_session.preferred_io_buffer_duration = Some(requested);
        }
        _ => return None,
    }
    // As with Cocoa conventions, a successful call need not write NSError**.
    Some(StubOutcome::Return(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::HashMap, sync::Arc};

    const BASE: u64 = 0x10000;
    const ERROR: u64 = BASE + 0x10;
    const SOLO: u64 = BASE + 0x80;
    const RECORD: u64 = BASE + 0x90;

    fn fixture() -> (FrameworkState, GuestMemory, StubArgs<'static>) {
        let mut g = FrameworkState::new();
        register_class(&mut g.objc);
        let mut mem = GuestMemory::new();
        mem.map_region(BASE, 0x1000);
        let a = StubArgs {
            name: "objc_msgSend",
            args: [0; 8],
            fp: [0; 8],
            call_site: 0,
            guest_pc: 0,
            on_main_thread: true,
            sp: 0,
            all_regs: [0; 31],
            addr_names: Arc::new(HashMap::from([
                (SOLO, "_AVAudioSessionCategorySoloAmbient".to_owned()),
                (RECORD, "_AVAudioSessionCategoryPlayAndRecord".to_owned()),
                (
                    BASE + 0xa0,
                    "_AVAudioSessionRouteChangeNotification".to_owned(),
                ),
            ])),
        };
        (g, mem, a)
    }

    fn session(g: &mut FrameworkState, mem: &mut GuestMemory, a: &StubArgs) -> u64 {
        match class_message(g, CLASS, "sharedInstance", a, mem) {
            Some(StubOutcome::Return(id)) => id,
            got => panic!("missing sharedInstance: {got:?}"),
        }
    }

    #[test]
    fn audio_session_availability_is_explicit_and_activation_is_control_only() {
        let (mut g, mut mem, mut a) = fixture();
        assert_eq!(session(&mut g, &mut mem, &a), 0);
        g.audio_session.set_available(true);
        assert!(g.objc.class_handle(CLASS).is_some());
        let id = session(&mut g, &mut mem, &a);
        assert_ne!(id, 0);
        assert_eq!(session(&mut g, &mut mem, &a), id);
        assert_eq!(g.objc.object_class(id), Some(CLASS));

        a.args[2] = 1;
        a.args[3] = ERROR;
        assert_eq!(
            instance_message(&mut g, id, "setActive:error:", &a, &mut mem),
            Some(StubOutcome::Return(1))
        );
        assert!(g.audio_session.active);
        g.audio_session.set_available(false);
        assert!(!g.audio_session.active);
        assert_eq!(session(&mut g, &mut mem, &a), 0);
        assert_eq!(
            instance_message(&mut g, id, "sampleRate", &a, &mut mem),
            Some(StubOutcome::ReturnFloat(0))
        );
        assert_eq!(
            instance_message(&mut g, id, "setActive:error:", &a, &mut mem),
            Some(StubOutcome::Return(0))
        );
        let error = mem.read_u64(ERROR).unwrap();
        assert_eq!(g.errors[&error].0, i64::from(u32::from_be_bytes(*b"!pla")));
    }

    #[test]
    fn audio_session_accepts_output_strings_and_rejects_input_import_with_nserror() {
        let (mut g, mut mem, mut a) = fixture();
        g.audio_session.set_available(true);
        let id = session(&mut g, &mut mem, &a);
        let solo = mem.read_u64(SOLO).unwrap();
        let recording = mem.read_u64(RECORD).unwrap();
        assert_eq!(
            g.get_string(solo),
            Some("AVAudioSessionCategorySoloAmbient")
        );
        assert_eq!(
            g.get_string(recording),
            Some("AVAudioSessionCategoryPlayAndRecord")
        );
        assert_eq!(mem.read_u64(BASE + 0xa0).unwrap(), 0);

        mem.write_u64(ERROR, 0xcafe).unwrap();
        a.args[2] = solo;
        a.args[3] = ERROR;
        assert_eq!(
            instance_message(&mut g, id, "setCategory:error:", &a, &mut mem),
            Some(StubOutcome::Return(1))
        );
        assert_eq!(mem.read_u64(ERROR).unwrap(), 0xcafe);
        a.args[2] = recording;
        assert_eq!(
            instance_message(&mut g, id, "setCategory:error:", &a, &mut mem),
            Some(StubOutcome::Return(0))
        );
        assert_eq!(g.audio_session.category, Category::SoloAmbient);
        let error = mem.read_u64(ERROR).unwrap();
        assert_eq!(g.objc.object_class(error), Some("NSError"));
        assert_eq!(g.errors[&error].0, 560_161_140);
        let Some(StubOutcome::Return(domain)) =
            instance_message(&mut g, error, "domain", &a, &mut mem)
        else {
            panic!("NSError is missing an OSStatus domain");
        };
        assert_eq!(g.get_string(domain), Some("NSOSStatusErrorDomain"));
    }

    #[test]
    fn audio_session_reads_exact_data_aliases_and_bounded_cfstring_layouts() {
        let (mut g, mut mem, mut a) = fixture();
        g.audio_session.set_available(true);
        let id = session(&mut g, &mut mem, &a);
        a.args[2] = SOLO;
        assert_eq!(
            instance_message(&mut g, id, "setCategory:error:", &a, &mut mem),
            Some(StubOutcome::Return(1))
        );
        let object = BASE + 0x100;
        let chars = BASE + 0x200;
        let playback = b"AVAudioSessionCategoryPlayback";
        mem.write_u64(object + 16, chars).unwrap();
        mem.write_u64(object + 24, playback.len() as u64).unwrap();
        mem.write_bytes(chars, playback).unwrap();
        a.args[2] = object;
        assert_eq!(
            instance_message(&mut g, id, "setCategory:error:", &a, &mut mem),
            Some(StubOutcome::Return(1))
        );
        assert_eq!(g.audio_session.category, Category::Playback);
        mem.write_u64(object + 24, 1_000_000).unwrap();
        assert_eq!(
            instance_message(&mut g, id, "setCategory:error:", &a, &mut mem),
            Some(StubOutcome::Return(0))
        );
        assert_eq!(g.audio_session.category, Category::Playback);
    }

    #[test]
    fn audio_session_float_preference_abi_keeps_preferences_separate_from_virtual_route() {
        let (mut g, mut mem, mut a) = fixture();
        g.audio_session.set_available(true);
        let id = session(&mut g, &mut mem, &a);
        a.args[2] = ERROR;
        a.args[3] = u64::MAX;
        a.fp[0] = 48_000f64.to_bits();
        assert_eq!(
            instance_message(&mut g, id, "setPreferredSampleRate:error:", &a, &mut mem),
            Some(StubOutcome::Return(1))
        );
        a.fp[0] = 0.02f64.to_bits();
        assert_eq!(
            instance_message(
                &mut g,
                id,
                "setPreferredIOBufferDuration:error:",
                &a,
                &mut mem
            ),
            Some(StubOutcome::Return(1))
        );
        assert_eq!(g.audio_session.preferred_sample_rate, Some(48_000.0));
        assert_eq!(g.audio_session.preferred_io_buffer_duration, Some(0.02));
        assert_eq!(
            instance_message(&mut g, id, "sampleRate", &a, &mut mem),
            Some(StubOutcome::ReturnFloat(44_100f64.to_bits()))
        );
        assert_eq!(
            instance_message(&mut g, id, "outputNumberOfChannels", &a, &mut mem),
            Some(StubOutcome::Return(2))
        );
        assert_eq!(
            instance_message(&mut g, id, "IOBufferDuration", &a, &mut mem),
            Some(StubOutcome::ReturnFloat((256.0f64 / 44_100.0).to_bits()))
        );
        assert!(g.audio_session.set_virtual_output(48_000, 1, 480));
        assert_eq!(
            instance_message(&mut g, id, "sampleRate", &a, &mut mem),
            Some(StubOutcome::ReturnFloat(48_000f64.to_bits()))
        );
        assert_eq!(
            instance_message(&mut g, id, "outputNumberOfChannels", &a, &mut mem),
            Some(StubOutcome::Return(1))
        );
        assert_eq!(
            instance_message(&mut g, id, "IOBufferDuration", &a, &mut mem),
            Some(StubOutcome::ReturnFloat(0.01f64.to_bits()))
        );
    }

    #[test]
    fn audio_session_invalid_configs_keep_the_previous_preference_and_use_mapped_error_out() {
        let (mut g, mut mem, mut a) = fixture();
        g.audio_session.set_available(true);
        let id = session(&mut g, &mut mem, &a);
        a.args[2] = ERROR;
        a.fp[0] = f64::NAN.to_bits();
        assert_eq!(
            instance_message(&mut g, id, "setPreferredSampleRate:error:", &a, &mut mem),
            Some(StubOutcome::Return(0))
        );
        let error = mem.read_u64(ERROR).unwrap();
        assert_eq!(g.errors[&error].0, -50);
        assert_eq!(g.audio_session.preferred_sample_rate, None);
        a.fp[0] = 44_100f64.to_bits();
        a.args[2] = BASE + 0xffc; // Not fully mapped as NSError**.
        assert_eq!(
            instance_message(&mut g, id, "setPreferredSampleRate:error:", &a, &mut mem),
            Some(StubOutcome::Return(0))
        );
        assert_eq!(g.audio_session.preferred_sample_rate, None);
        a.args[2] = 0;
        a.fp[0] = f64::INFINITY.to_bits();
        assert_eq!(
            instance_message(
                &mut g,
                id,
                "setPreferredIOBufferDuration:error:",
                &a,
                &mut mem
            ),
            Some(StubOutcome::Return(0))
        );
        assert_eq!(g.audio_session.preferred_io_buffer_duration, None);
    }
}
