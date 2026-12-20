use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    System,
    Light,
    #[default]
    Dark,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkMode {
    #[default]
    Offline,
    ApprovedHosts,
    AllPublicHosts,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Folder {
    pub name: String,
    pub path: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferences {
    pub theme: Theme,
    pub accent: u8,
    pub status: bool,
    pub clock24: bool,
    pub window_scale: u16,
    pub folders: Vec<Folder>,
    pub files: Vec<PathBuf>,
    pub hidden: Vec<PathBuf>,
    pub last_opened: BTreeMap<PathBuf, u64>,
    pub watch_folders: bool,
    pub network_mode: NetworkMode,
    pub public_hosts: Vec<String>,
    pub screen: String,
    pub high_density: bool,
    pub maximized: bool,
    pub audio: bool,
    pub wasapi: bool,
    pub vsync: bool,
    pub startup_steps: Option<u32>,
    pub live_display_timeout_ms: Option<u32>,
    pub trace_rejected_shaders: bool,
    pub profile_asset_loading: bool,
    pub profile_guest_callbacks: bool,
    pub experimental_sampled_uv_effects: bool,
    pub experimental_vulkan_fbo: bool,
    pub experimental_wide_vulkan_batch: bool,
    pub experimental_effect_performance: bool,
    pub experimental_resident_present: bool,
    pub experimental_resident_plain: bool,
    pub experimental_fast_cpu_pairs: bool,
    pub experimental_fast_instruction_slice: bool,
    pub experimental_fast_string_paths: bool,
    pub game_log_console: bool,
    pub debug_logging: bool,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            theme: Theme::Dark,
            accent: 0,
            status: true,
            clock24: true,
            window_scale: 100,
            folders: Vec::new(),
            files: Vec::new(),
            hidden: Vec::new(),
            last_opened: BTreeMap::new(),
            watch_folders: true,
            network_mode: NetworkMode::Offline,
            public_hosts: Vec::new(),
            screen: "844x390".into(),
            high_density: true,
            maximized: false,
            audio: true,
            wasapi: cfg!(windows),
            vsync: true,
            startup_steps: None,
            live_display_timeout_ms: None,
            trace_rejected_shaders: false,
            profile_asset_loading: false,
            profile_guest_callbacks: false,
            experimental_sampled_uv_effects: false,
            experimental_vulkan_fbo: false,
            experimental_wide_vulkan_batch: false,
            experimental_effect_performance: false,
            experimental_resident_present: false,
            experimental_resident_plain: false,
            experimental_fast_cpu_pairs: false,
            experimental_fast_instruction_slice: false,
            experimental_fast_string_paths: false,
            game_log_console: true,
            debug_logging: false,
        }
    }
}

impl Preferences {
    pub fn file_path() -> Result<PathBuf> {
        Ok(directories::ProjectDirs::from("", "Wineglass", "Launcher")
            .context("No launcher settings directory")?
            .config_dir()
            .join("library.json"))
    }

    pub fn load(path: &Path) -> Result<Self> {
        let f = match File::open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e.into()),
        };
        let mut bytes = Vec::new();
        f.take(1_048_577).read_to_end(&mut bytes)?;
        anyhow::ensure!(bytes.len() <= 1_048_576, "Settings exceed 1 MiB");
        #[derive(Deserialize)]
        struct Migration {
            network_mode: Option<NetworkMode>,
            #[serde(default, deserialize_with = "present_bool")]
            online: Option<bool>,
        }
        fn present_bool<'de, D: serde::Deserializer<'de>>(
            d: D,
        ) -> std::result::Result<Option<bool>, D::Error> {
            bool::deserialize(d).map(Some)
        }
        let mut settings: Self =
            serde_json::from_slice(&bytes).context("Could not read launcher settings")?;
        let migration: Migration =
            serde_json::from_slice(&bytes).context("Invalid legacy launcher settings")?;
        if let Some(online) = migration.online {
            // Legacy only ever granted approval-list access. Mixed old and
            // new forms are ambiguous: retain the list but launch offline.
            settings.network_mode = if migration.network_mode.is_none() && online {
                NetworkMode::ApprovedHosts
            } else {
                NetworkMode::Offline
            };
        }
        Ok(settings)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let dir = path.parent().context("Settings path has no parent")?;
        fs::create_dir_all(dir)?;
        let tmp = dir.join(format!(
            ".wineglass-launcher-{}-{}.tmp",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ));
        let bytes = serde_json::to_vec_pretty(self)?;
        anyhow::ensure!(bytes.len() <= 1_048_576, "Settings exceed 1 MiB");
        let mut file = File::create_new(&tmp)?;
        let written = file.write_all(&bytes).and_then(|_| file.sync_all());
        drop(file);
        let result = written.and_then(|_| fs::rename(&tmp, path));
        if result.is_err() {
            let _ = fs::remove_file(tmp);
        }
        result.context("Could not save launcher settings")
    }
}
