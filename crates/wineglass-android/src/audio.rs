//! Guest audio for the Android host.
//!
//! Playback is AAudio-backed (`wineglass_host::audio_aaudio`), reachable through
//! the same `AudioBridge` provider hook Windows uses. Like the desktop CLI, it
//! stays off unless the host explicitly opts in, so a guest that asks for audio
//! gets AudioToolbox's honest "no output" answer by default instead of a sink
//! that silently discards samples.

/// Whether a real host PCM output provider should be opened for the guest.
///
/// Mirrors the CLI's `WINEGLASS_ENABLE_AUDIO` opt-in. When this is false the
/// guest audio bridge is disabled and advertises no output; when true the
/// Android AAudio sink is used.
pub fn host_output_available() -> bool {
    std::env::var_os("WINEGLASS_ENABLE_AUDIO").is_some()
}
