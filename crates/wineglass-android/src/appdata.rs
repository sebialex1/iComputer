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
}

impl Data {
    pub fn new(app: &AndroidApp, wake: Arc<AtomicBool>) -> Self {
        let paths = Paths::resolve(app);
        paths.create();
        let log = Log::open(paths.log_file());
        Self { paths, log, wake }
    }

    pub fn external_root(&self) -> Option<&Path> {
        None
    }
}
