//! The application library: reading IPAs, scanning sources and importing.
//!
//! An IPA is a zip with one `Payload/*.app/Info.plist`. The desktop launcher
//! already reads the CFBundle keys and the home-screen icon from it; this is
//! the same reader adapted to Android's storage layout.
//!
//! Android has no document picker in this build, so an import is: files placed
//! in the app's `import` drop folder are copied into `apps` and indexed. Both
//! folders are scanned; nothing outside them is touched.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{ensure, Context, Result};
use plist::Value;
use zip::ZipArchive;

use super::icons::{decode_png, DecodedIcon};

const MANIFEST_LIMIT: u64 = 512 * 1024;
const ICON_LIMIT: u64 = 4 * 1024 * 1024;
const ENTRY_LIMIT: usize = 50_000;
/// Upper bound on bundles read per scan, so a folder full of junk cannot stall
/// the first frame.
const SCAN_LIMIT: usize = 400;

/// How the phone should be held while this app runs, taken from the bundle's
/// supported interface orientations.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum LaunchOrientation {
    /// No preference, or both orientations supported: let the sensor decide.
    #[default]
    Any,
    Landscape,
    Portrait,
}

#[derive(Debug)]
pub(crate) struct AppInfo {
    pub name: String,
    pub id: String,
    pub version: String,
    pub bytes: u64,
    pub modified: Option<SystemTime>,
    pub icon: Option<DecodedIcon>,
    /// Why no icon could be read, when an icon entry existed but failed. This
    /// is how a damaged archive shows up: the metadata reads, the icon does not.
    pub icon_error: Option<String>,
    pub orientation: LaunchOrientation,
}

#[derive(Debug)]
pub(crate) struct Entry {
    pub path: PathBuf,
    pub group: String,
    pub info: Arc<AppInfo>,
}

pub(crate) fn is_ipa(path: &Path) -> bool {
    path.extension()
        .and_then(|v| v.to_str())
        .is_some_and(|v| v.eq_ignore_ascii_case("ipa"))
}

fn read_limited(archive: &mut ZipArchive<File>, name: &str, max: u64) -> Result<Vec<u8>> {
    let entry = archive.by_name(name)?;
    ensure!(
        !entry.is_symlink() && entry.size() <= max,
        "Unsafe or oversized IPA metadata entry"
    );
    let mut bytes = Vec::with_capacity(entry.size() as usize);
    entry.take(max + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= max, "Oversized IPA metadata entry");
    Ok(bytes)
}

fn field(dict: &plist::Dictionary, key: &str) -> Option<String> {
    let value = dict.get(key)?.as_string()?.trim();
    let value: String = value
        .chars()
        .filter(|c| !c.is_control())
        .take(200)
        .collect();
    (!value.is_empty()).then_some(value)
}

fn icon_names(dict: &plist::Dictionary) -> Vec<String> {
    let mut names = Vec::new();
    for key in ["CFBundleIcons", "CFBundleIcons~ipad"] {
        if let Some(primary) = dict
            .get(key)
            .and_then(Value::as_dictionary)
            .and_then(|v| v.get("CFBundlePrimaryIcon"))
            .and_then(Value::as_dictionary)
        {
            add_icon_names(primary, &mut names);
        }
    }
    add_icon_names(dict, &mut names);
    names.sort();
    names.dedup();
    names
}

fn add_icon_names(dict: &plist::Dictionary, names: &mut Vec<String>) {
    if let Some(name) = field(dict, "CFBundleIconFile") {
        names.push(name);
    }
    if let Some(files) = dict.get("CFBundleIconFiles").and_then(Value::as_array) {
        names.extend(
            files
                .iter()
                .take(32)
                .filter_map(Value::as_string)
                .filter(|s| s.len() <= 200)
                .map(str::to_owned),
        );
    }
}

/// The orientations a bundle declares. iPad-only keys are ignored because this
/// build runs on phones, where the phone key is what iOS honours.
fn launch_orientation(dict: &plist::Dictionary) -> LaunchOrientation {
    let Some(items) = dict
        .get("UISupportedInterfaceOrientations")
        .and_then(Value::as_array)
    else {
        return LaunchOrientation::Any;
    };
    let mut landscape = false;
    let mut portrait = false;
    for item in items.iter().take(32).filter_map(Value::as_string) {
        if item.contains("Landscape") {
            landscape = true;
        } else if item.contains("Portrait") {
            portrait = true;
        }
    }
    match (landscape, portrait) {
        (true, false) => LaunchOrientation::Landscape,
        (false, true) => LaunchOrientation::Portrait,
        _ => LaunchOrientation::Any,
    }
}

/// Reads the bundle metadata and the largest usable home-screen icon.
pub(crate) fn read_ipa(path: &Path) -> Result<AppInfo> {
    let path = path.canonicalize()?;
    ensure!(is_ipa(&path) && path.is_file(), "Not an IPA");
    let file = File::open(&path)?;
    let metadata = file.metadata()?;
    let bytes = metadata.len();
    let modified = metadata.modified().ok();
    let mut archive = ZipArchive::new(file).context("Not a readable IPA archive")?;
    ensure!(archive.len() <= ENTRY_LIMIT, "IPA has too many entries");
    let mut manifests: Vec<_> = archive
        .file_names()
        .filter(|name| {
            let mut parts = name.split('/');
            parts.next() == Some("Payload")
                && parts.next().is_some_and(|v| {
                    v.ends_with(".app") && !v.contains(['\\', ':']) && v.len() < 240
                })
                && parts.next() == Some("Info.plist")
                && parts.next().is_none()
        })
        .map(str::to_owned)
        .collect();
    ensure!(manifests.len() == 1, "Expected exactly one app in the IPA");
    let manifest = manifests.pop().unwrap();
    let data = read_limited(&mut archive, &manifest, MANIFEST_LIMIT)?;
    let plist = Value::from_reader(Cursor::new(data))?;
    let dict = plist.as_dictionary().context("Invalid IPA Info.plist")?;
    let name = field(dict, "CFBundleDisplayName")
        .or_else(|| field(dict, "CFBundleName"))
        .unwrap_or_else(|| {
            path.file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        });
    let id = field(dict, "CFBundleIdentifier").unwrap_or_default();
    let version = field(dict, "CFBundleShortVersionString")
        .or_else(|| field(dict, "CFBundleVersion"))
        .unwrap_or_default();
    let orientation = launch_orientation(dict);
    let homes = icon_names(dict);
    let root = manifest.strip_suffix("Info.plist").unwrap();
    let mut candidates: Vec<_> = archive
        .file_names()
        .filter_map(|entry| {
            let leaf = entry.strip_prefix(root)?;
            if leaf.contains(['/', '\\', ':']) || leaf.len() > 200 {
                return None;
            }
            let stem = leaf.strip_suffix(".png")?;
            let normalized = stem.split('~').next()?.split('@').next()?;
            let named = homes
                .iter()
                .any(|home| home.trim_end_matches(".png").split('@').next() == Some(normalized));
            let conventional = normalized.to_ascii_lowercase().starts_with("appicon")
                || matches!(
                    normalized.to_ascii_lowercase().as_str(),
                    "icon" | "icon-60" | "icon-72" | "icon-76"
                );
            (named || conventional).then(|| (named, entry.to_owned()))
        })
        .collect();
    candidates.sort_by_key(|(named, _)| !*named);
    let mut icon: Option<DecodedIcon> = None;
    let mut icon_error: Option<String> = None;
    for (_, key) in candidates.into_iter().take(24) {
        let leaf = key.rsplit('/').next().unwrap_or(&key).to_string();
        let decoded = read_limited(&mut archive, &key, ICON_LIMIT)
            .and_then(|data| decode_png(&data).map_err(|error| error));
        match decoded {
            Ok(decoded) => {
                let bigger = icon
                    .as_ref()
                    .is_none_or(|best| decoded.width * decoded.height > best.width * best.height);
                if bigger {
                    icon = Some(decoded);
                }
            }
            Err(error) => {
                if icon_error.is_none() {
                    icon_error = Some(format!("{leaf}: {error}"));
                }
            }
        }
    }
    Ok(AppInfo {
        name,
        id,
        version,
        bytes,
        modified,
        icon,
        icon_error,
        orientation,
    })
}

/// The display group for a bundle: the source folder it lives in.
///
/// The imported library and the drop folder get stable names; a bundle inside
/// a subfolder of the library is grouped under that folder, which is how a
/// larger library keeps its sources apart.
pub(crate) fn group_for(path: &Path, apps: &Path, import: &Path) -> String {
    let parent = path.parent().unwrap_or(Path::new(""));
    if parent == import {
        "Drop folder".into()
    } else if parent == apps {
        "Imported".into()
    } else {
        parent
            .file_name()
            .map(|v| v.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Other".into())
    }
}

/// Which of two copies of the same app to show: the installed copy in the
/// library beats a file still sitting in the drop folder, then the newer file.
fn preferred_over(candidate: &Entry, current: &Entry) -> bool {
    let candidate_library = candidate.group == "Imported";
    let current_library = current.group == "Imported";
    if candidate_library != current_library {
        return candidate_library;
    }
    match (candidate.info.modified, current.info.modified) {
        (Some(a), Some(b)) if a != b => return a > b,
        _ => {}
    }
    candidate.path < current.path
}

/// Scans the imported library and the drop folder.
///
/// `cache` keeps previously read metadata alive between scans; a bundle is
/// re-read only when its size or modification time changed.
pub(crate) fn scan(
    apps: &Path,
    import: &Path,
    cache: &mut BTreeMap<PathBuf, Arc<AppInfo>>,
    log: &crate::logfile::Log,
) -> (Vec<Entry>, Vec<String>) {
    let mut warnings = Vec::new();
    let mut found: Vec<(String, PathBuf)> = Vec::new();
    let mut seen = HashSet::new();

    if let Ok(dir) = fs::read_dir(apps) {
        for entry in dir.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_file() && is_ipa(&path) {
                found.push((group_for(&path, apps, import), path));
            } else if kind.is_dir() {
                if let Ok(inner) = fs::read_dir(&path) {
                    for nested in inner.flatten() {
                        let nested = nested.path();
                        if nested.is_file() && is_ipa(&nested) {
                            found.push((group_for(&nested, apps, import), nested));
                        }
                    }
                }
            }
        }
    } else {
        warnings.push(format!(
            "cannot read the library folder: {}",
            apps.display()
        ));
    }

    // A file in both folders is the same app: importing copies from the drop
    // folder into the library and leaves the source behind, so the installed
    // copy wins and the duplicate is skipped rather than shown twice.
    let library_names: HashSet<String> = found
        .iter()
        .filter_map(|(_, path)| path.file_name())
        .map(|name| name.to_string_lossy().to_ascii_lowercase())
        .collect();

    if let Ok(dir) = fs::read_dir(import) {
        for entry in dir.flatten() {
            let path = entry.path();
            if !path.is_file() || !is_ipa(&path) {
                continue;
            }
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            if library_names.contains(&name) {
                continue;
            }
            found.push((group_for(&path, apps, import), path));
        }
    } else {
        warnings.push(format!("cannot read the drop folder: {}", import.display()));
    }

    found.sort_by(|a, b| a.1.cmp(&b.1));
    let mut entries = Vec::new();
    for (group, path) in found {
        if entries.len() >= SCAN_LIMIT {
            warnings.push(format!("library truncated at {SCAN_LIMIT} bundles"));
            break;
        }
        let Ok(canonical) = path.canonicalize() else {
            warnings.push(format!("unreadable bundle: {}", path.display()));
            continue;
        };
        if !seen.insert(canonical.clone()) {
            continue;
        }
        let cached = cache.get(&canonical).filter(|info| {
            fs::metadata(&canonical)
                .is_ok_and(|m| m.modified().ok() == info.modified && m.len() == info.bytes)
        });
        let info = match cached {
            Some(info) => info.clone(),
            None => match read_ipa(&canonical) {
                Ok(info) => {
                    let info = Arc::new(info);
                    cache.insert(canonical.clone(), info.clone());
                    info
                }
                Err(error) => {
                    warnings.push(format!(
                        "{}: {error}",
                        canonical.file_name().unwrap_or_default().to_string_lossy()
                    ));
                    continue;
                }
            },
        };
        if let Some(error) = &info.icon_error {
            let name = canonical.file_name().unwrap_or_default().to_string_lossy();
            if info.icon.is_none() {
                // No icon at all is what the user sees, so it belongs in the
                // notice bar as well as the log.
                warnings.push(format!(
                    "{name}: no icon could be read, the archive may be damaged ({error})"
                ));
            } else {
                // A single unreadable icon entry is common in otherwise usable
                // archives; log it without nagging on the launcher screen.
                crate::wlog!(log, "icon: {name}: unusable icon entry ({error})");
            }
        }
        entries.push(Entry {
            path: canonical,
            group,
            info,
        });
    }

    // The same app can be on the phone twice: a copy left in the drop folder
    // next to the installed one, or two differently named downloads of the same
    // IPA. Two identical tiles are confusing, so one bundle per identifier is
    // kept: the installed copy wins, then the newest file.
    let mut unique: Vec<Entry> = Vec::with_capacity(entries.len());
    let mut seen_ids: BTreeMap<String, usize> = BTreeMap::new();
    let mut collapsed = 0usize;
    for entry in entries {
        let key = if entry.info.id.is_empty() {
            format!("path:{}", entry.path.display())
        } else {
            entry.info.id.clone()
        };
        match seen_ids.get(&key).copied() {
            None => {
                seen_ids.insert(key, unique.len());
                unique.push(entry);
            }
            Some(index) => {
                collapsed += 1;
                if preferred_over(&entry, &unique[index]) {
                    unique[index] = entry;
                }
            }
        }
    }
    let mut entries = unique;
    if collapsed > 0 {
        crate::wlog!(log, "library: {collapsed} duplicate bundle(s) hidden");
    }

    entries.sort_by(|a, b| {
        a.group
            .cmp(&b.group)
            .then_with(|| a.info.name.to_lowercase().cmp(&b.info.name.to_lowercase()))
    });
    let alive: HashSet<PathBuf> = entries.iter().map(|e| e.path.clone()).collect();
    cache.retain(|path, _| alive.contains(path));
    crate::wlog!(
        log,
        "library scanned: {} bundle(s) from {} source folder(s)",
        entries.len(),
        entries
            .iter()
            .map(|e| e.group.as_str())
            .collect::<HashSet<_>>()
            .len()
    );
    (entries, warnings)
}

#[derive(Debug, Default)]
pub(crate) struct ImportReport {
    pub copied: Vec<String>,
    pub skipped: Vec<String>,
    pub failed: Vec<(String, String)>,
}

/// Copies every IPA in the drop folder into the library.
///
/// Nothing is moved or deleted: the drop folder keeps its files, and an IPA
/// already present in the library is skipped by name.
pub(crate) fn import_from_drop(import: &Path, apps: &Path) -> Result<ImportReport> {
    fs::create_dir_all(apps).context("Cannot create the library folder")?;
    let mut report = ImportReport::default();
    let dir = fs::read_dir(import).context("Cannot read the drop folder")?;
    let mut sources: Vec<PathBuf> = dir
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && is_ipa(p))
        .collect();
    sources.sort();
    for source in sources {
        let Some(name) = source.file_name().map(|v| v.to_owned()) else {
            continue;
        };
        let destination = apps.join(&name);
        if destination.exists() {
            report.skipped.push(name.to_string_lossy().into_owned());
            continue;
        }
        match fs::copy(&source, &destination) {
            Ok(_) => report.copied.push(name.to_string_lossy().into_owned()),
            Err(error) => report
                .failed
                .push((name.to_string_lossy().into_owned(), error.to_string())),
        }
    }
    Ok(report)
}

/// Truncates to `n` characters with an ellipsis, counted in characters so a
/// multi-byte name cannot be split mid-codepoint.
pub(crate) fn elide(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.into()
    } else if n == 0 {
        String::new()
    } else {
        s.chars().take(n - 1).chain(std::iter::once('…')).collect()
    }
}

pub(crate) fn size_label(bytes: u64) -> String {
    if bytes >= 1_000_000_000 {
        format!("{:.2} GB", bytes as f64 / 1e9)
    } else if bytes >= 1_000_000 {
        format!("{:.1} MB", bytes as f64 / 1e6)
    } else {
        format!("{} KB", (bytes / 1000).max(1))
    }
}

/// Relative time for the "Last opened" row.
pub(crate) fn opened_label(opened: Option<u64>) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let Some(opened) = opened else {
        return "Never".into();
    };
    let ago = now.saturating_sub(opened);
    match ago {
        0..=59 => "Just now".into(),
        60..=3599 => format!("{} min ago", ago / 60),
        3600..=86_399 => format!("{} h ago", ago / 3600),
        _ => format!("{} d ago", ago / 86_400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elide_counts_characters_and_keeps_names_intact() {
        assert_eq!(elide("Notes", 8), "Notes");
        assert_eq!(elide("Wineglass Player", 8), "Winegla…");
        assert_eq!(elide("Joyeux Noël", 40), "Joyeux Noël");
        assert_eq!(elide("abc", 0), "");
    }

    #[test]
    fn grouping_names_the_source_folder_of_each_bundle() {
        let apps = Path::new("/data/apps");
        let import = Path::new("/data/import");
        assert_eq!(
            group_for(Path::new("/data/apps/Notes.ipa"), apps, import),
            "Imported"
        );
        assert_eq!(
            group_for(Path::new("/data/import/Notes.ipa"), apps, import),
            "Drop folder"
        );
        assert_eq!(
            group_for(Path::new("/data/apps/Classics/Doom.ipa"), apps, import),
            "Classics"
        );
    }
}
