//! Host OS services layer for iComputer / Wineglass.
//!
//! Exposes real host wall-clock time, monotonic time, local timezone,
//! battery level/state, and mediated HTTP/HTTPS + BSD socket networking.
//! No hardcoded epochs or fake battery percentages exist here.

#[cfg(target_os = "android")]
pub mod audio_aaudio;
#[cfg(not(windows))]
pub mod audio_decode;
pub mod audio_mp3;
pub mod audio_output;
#[cfg(windows)]
pub mod audio_wasapi;
#[cfg(windows)]
pub mod audio_windows;
pub mod battery;
pub mod diag;
pub mod link;
pub mod net;
pub mod time;

pub use battery::{read_battery, BatteryInfo, BatteryState};
pub use link::{list_links, primary_link, LinkInfo, LinkKind};
pub use net::{HttpRequest, HttpResponse, NetworkError, NetworkPolicy, SocketTable};
pub use time::{local_time, monotonic_nanos, unix_time, unix_time_f64, LocalTimeInfo, UnixTime};

pub mod reachability;

pub mod app_storage;
