//! Storage layout for the Android app.
//!
//! Everything lives inside the app's own scoped-storage directory: imported
//! bundles, per-app data, and the log the in-app viewer reads. No broad
//! storage permission is requested anywhere.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use android_activity::AndroidApp;

use crate::logfile::Log;

#[derive(Clone)]
pub struct Paths {
    pub files: PathBuf,
    pub apps: PathBuf,
    pub logs: PathBuf,
    pub import: PathBuf,
}

impl Paths {
    pub fn resolve(app: &AndroidApp) -> Self {
        let files = app
            .internal_data_path()
            .map(|p| p.join("files"))
            .unwrap_or_else(|| PathBuf::from("/data/local/tmp/wineglass"));
        let apps = files.join("apps");
        let logs = files.join("logs");
        let import = files.join("import");
        Self {
            files,
            apps,
            logs,
            import,
        }
    }

    pub fn log_file(&self) -> PathBuf {
        self.logs.join("wineglass.log")
    }

    pub fn create(&self) {
        for dir in [&self.files, &self.apps, &self.logs, &self.import] {
            let _ = fs::create_dir_all(dir);
        }
    }
}

/// Shared state the launcher UI, guest session and intents all need.
#[derive(Clone)]
pub struct Data {
    pub paths: Paths,
    pub log: Log,
    pub wake: Arc<AtomicBool>,
    /// The device's language tag, read once from the platform at startup so the
    /// launcher can choose a translation without a JNI call per frame.
    pub locale: Option<String>,
}

impl Data {
    pub fn new(app: &AndroidApp, wake: Arc<AtomicBool>) -> Self {
        let paths = Paths::resolve(app);
        paths.create();
        wineglass_host::diag::rotate_if_larger(&paths.log_file(), LOG_MAX_BYTES);
        let log = Log::open(paths.log_file());
        init_diagnostics(&paths, &log);
        let locale = crate::intent::system_locale(app);
        Self {
            paths,
            log,
            wake,
            locale,
        }
    }

    pub fn external_root(&self) -> Option<&Path> {
        None
    }
}

/// Upper bound for the live log; older content rotates to `wineglass.log.1`.
const LOG_MAX_BYTES: u64 = 512 * 1024;

/// Rotates the log, reports a crash left by the previous run, and installs
/// the panic hook. Called once, before the log is opened.
fn init_diagnostics(paths: &Paths, log: &Log) {
    let marker = paths.logs.join("crash.marker");
    if let Some(text) = wineglass_host::diag::take_marker(&marker) {
        crate::wlog!(log, "previous run crashed: {text}");
    }
    let hook_log = log.clone();
    let hook_marker = marker;
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown".into());
        let payload = info.payload();
        let message = payload
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "non-string panic".into());
        let thread = std::thread::current().name().unwrap_or("unnamed").to_string();
        let line = wineglass_host::diag::format_panic(&location, &message, &thread);
        crate::wlog!(hook_log, "{line}");
        wineglass_host::diag::write_marker(&hook_marker, &line);
        previous(info);
    }));
}
