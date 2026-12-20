//! Launcher preferences, persisted as JSON next to the app's files.
//!
//! The shape mirrors what the desktop launcher keeps that has a meaning on a
//! phone: hidden bundles, recently opened timestamps, and the two appearance
//! choices the Android build actually honours. Writes go through a temporary
//! file and a rename so a kill mid-save cannot leave a truncated file.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};

const LIMIT: usize = 1_048_576;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Preferences {
    pub hidden: Vec<PathBuf>,
    pub last_opened: BTreeMap<PathBuf, u64>,
    pub accent: usize,
    pub opaque: bool,
    /// Whether returning to the launcher rescans the library. Real behaviour:
    /// it gates the rescan the host asks for through `reloaded`.
    pub rescan_on_resume: bool,
    /// Launcher chrome that the user can actually change: the icon edge in
    /// points and how many icons fit in a row.
    pub icon_size: u8,
    pub columns: u8,
    /// The folder of IPAs the user picked, shown in Settings and checked again
    /// whenever the app comes back so new files show up on their own.
    pub folder_label: Option<String>,
    pub folder_tree: Option<String>,
    /// How much of each screen edge belongs to the guest instead of the system
    /// back gesture: `0` for no exclusion, `1` for both side edges, plus the
    /// band geometry in whole dp. Read by `crate::gestures`, which applies it to
    /// the window; whole dp keeps the file readable and the settings comparable.
    pub gesture_edges: u8,
    pub gesture_edge_dp: u16,
    pub gesture_band_dp: u16,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            hidden: Vec::new(),
            last_opened: BTreeMap::new(),
            accent: 0,
            opaque: false,
            rescan_on_resume: true,
            icon_size: 64,
            columns: 4,
            folder_label: None,
            folder_tree: None,
            gesture_edges: 0,
            gesture_edge_dp: 24,
            gesture_band_dp: 200,
        }
    }
}

impl Preferences {
    pub(crate) fn load(path: &Path) -> Result<Self> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default())
            }
            Err(error) => return Err(error.into()),
        };
        let mut bytes = Vec::new();
        file.take(LIMIT as u64 + 1).read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= LIMIT, "Launcher settings are too large");
        let mut prefs: Self =
            serde_json::from_slice(&bytes).context("Could not read launcher settings")?;
        // An index from a newer build or a hand-edited file must not panic the
        // palette lookup.
        prefs.accent = prefs.accent.min(3);
        prefs.icon_size = prefs.icon_size.clamp(40, 80);
        prefs.columns = prefs.columns.clamp(3, 5);
        Ok(prefs)
    }

    pub(crate) fn save(&self, path: &Path) -> Result<()> {
        let dir = path.parent().context("Settings path has no parent")?;
        fs::create_dir_all(dir)?;
        let tmp = dir.join(format!(".launcher-{}.tmp", std::process::id()));
        let bytes = serde_json::to_vec_pretty(self)?;
        ensure!(bytes.len() <= LIMIT, "Launcher settings are too large");
        let mut file = File::create(&tmp)?;
        let written = file.write_all(&bytes).and_then(|_| file.sync_all());
        drop(file);
        let result = written.and_then(|_| fs::rename(&tmp, path));
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result.context("Could not save launcher settings")
    }

    pub(crate) fn is_hidden(&self, path: &Path) -> bool {
        self.hidden.iter().any(|hidden| hidden == path)
    }

    pub(crate) fn hide(&mut self, path: &Path) {
        if !self.is_hidden(path) {
            self.hidden.push(path.to_path_buf());
        }
    }

    pub(crate) fn restore(&mut self, path: &Path) {
        self.hidden.retain(|hidden| hidden != path);
    }

    pub(crate) fn mark_opened(&mut self, path: &Path, when: u64) {
        self.last_opened.insert(path.to_path_buf(), when);
    }

    /// Drops every trace of a bundle that was deleted from the library, so a
    /// re-import of the same path starts clean.
    pub(crate) fn forget(&mut self, path: &Path) {
        self.hidden.retain(|hidden| hidden != path);
        self.last_opened.remove(path);
    }

    pub(crate) fn opened(&self, path: &Path) -> Option<u64> {
        self.last_opened.get(path).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preferences_survive_a_json_round_trip() {
        let mut prefs = Preferences::default();
        prefs.hide(Path::new("/data/apps/Notes.ipa"));
        prefs.mark_opened(Path::new("/data/apps/Notes.ipa"), 41);
        prefs.accent = 2;
        prefs.opaque = true;
        let text = serde_json::to_string_pretty(&prefs).unwrap();
        let back: Preferences = serde_json::from_str(&text).unwrap();
        assert_eq!(prefs, back);
    }

    #[test]
    fn missing_fields_fall_back_to_defaults() {
        let prefs: Preferences = serde_json::from_str("{}").unwrap();
        assert_eq!(prefs, Preferences::default());
    }
}
