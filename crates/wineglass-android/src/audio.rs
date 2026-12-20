//! Guest audio for the Android host.
//!
//! Playback is AAudio-backed (`wineglass_host::audio_aaudio`), reachable through
//! the same `AudioBridge` provider hook Windows uses. Like the desktop CLI, it
//! stays off unless the host explicitly opts in, so a guest that asks for audio
//! gets AudioToolbox's honest "no output" answer by default instead of a sink
//! that silently discards samples.

/// Whether a real host PCM output provider should be opened for the guest.
///
/// A phone always has an output device and there is no command line to opt in,
/// so the Android host always offers the AAudio sink. Opened lazily, so a guest
/// that never plays a sound costs nothing.
pub fn host_output_available() -> bool {
    true
}
