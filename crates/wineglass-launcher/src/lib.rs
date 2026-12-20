pub const BUILD_TITLE: &str = concat!("Wineglass ", env!("WINEGLASS_REVISION"));
mod launch;
mod library;
mod prefs;
pub use launch::LaunchPlan;
pub use library::{is_ipa, read_ipa, scan_folder, AppIcon, AppInfo};
pub use prefs::{Folder, NetworkMode, Preferences, Theme};

mod log_tail;
pub use log_tail::{LogTail, LogTarget};
mod picker;
pub use picker::{validate_local_path, PickKind, Picker};
mod runtime_bundle;
pub use runtime_bundle::{materialize_runtime, verify_runtime_bytes};
