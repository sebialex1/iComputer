use anyhow::Result;
#[cfg(feature = "bundled-runtime")]
use anyhow::{ensure, Context};
use std::path::{Path, PathBuf};

#[cfg(feature = "bundled-runtime")]
const ID: &str = include_str!(concat!(env!("OUT_DIR"), "/runtime-id.txt"));
#[cfg(all(feature = "bundled-runtime", windows))]
const PAYLOAD: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/icomputer.exe"));

pub fn resolve(launcher: &Path, override_path: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(path) = development_override(override_path) {
        return Ok(path);
    }
    #[cfg(all(feature = "bundled-runtime", windows))]
    {
        let _ = launcher;
        let dirs = directories::ProjectDirs::from("", "Wineglass", "Launcher")
            .context("No launcher cache directory")?;
        wineglass_launcher::materialize_runtime(
            &dirs.cache_dir().join("bundled-runtime"),
            ID,
            PAYLOAD,
        )
    }
    #[cfg(not(all(feature = "bundled-runtime", windows)))]
    {
        let path = launcher.with_file_name(if cfg!(windows) {
            "icomputer.exe"
        } else {
            "icomputer"
        });
        verify_runtime(&path)?;
        Ok(path)
    }
}

pub fn verify_runtime(path: &Path) -> Result<()> {
    #[cfg(all(feature = "bundled-runtime", windows))]
    return wineglass_launcher::verify_runtime_bytes(path, PAYLOAD);
    #[cfg(all(feature = "bundled-runtime", not(windows)))]
    {
        use std::{fs, io::Read};
        let meta = fs::symlink_metadata(path)
            .context("The AppImage is missing its bundled Wineglass runtime")?;
        ensure!(
            meta.is_file() && !meta.file_type().is_symlink(),
            "Unsafe bundled runtime path"
        );
        ensure!(
            (128..=256 * 1024 * 1024).contains(&meta.len()),
            "Unexpected bundled runtime size"
        );
        let file = fs::File::open(path)?;
        let mut hasher = blake3::Hasher::new();
        hasher.update_reader(file.take(256 * 1024 * 1024 + 1))?;
        ensure!(
            hasher.finalize().to_hex().as_str() == ID,
            "The runtime does not match this release"
        );
        return Ok(());
    }
    #[cfg(not(feature = "bundled-runtime"))]
    {
        let _ = path;
        Ok(())
    }
}

#[cfg(feature = "bundled-runtime")]
pub fn verify_bundle() -> Result<()> {
    #[cfg(windows)]
    {
        use std::{
            fs,
            time::{SystemTime, UNIX_EPOCH},
        };
        let scratch = std::env::temp_dir().join(format!(
            "wineglass-verify-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ));
        fs::create_dir(&scratch)?;
        let result = wineglass_launcher::materialize_runtime(&scratch, ID, PAYLOAD)
            .and_then(|path| probe_help(&path));
        let cache = scratch.join(ID);
        let _ = fs::remove_file(cache.join("icomputer.exe"));
        let _ = fs::remove_dir(cache);
        let _ = fs::remove_dir(scratch);
        result
    }
    #[cfg(not(windows))]
    {
        let exe = std::env::current_exe()?;
        let path = resolve(&exe, None)?;
        probe_help(&path)
    }
}

#[cfg(feature = "bundled-runtime")]
fn probe_help(path: &Path) -> Result<()> {
    verify_runtime(path)?;
    // No guest, shell, or app metadata. This is the runtime's built-in help only.
    let mut command = std::process::Command::new(path);
    for (key, _) in std::env::vars_os() {
        if key
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("WINEGLASS_")
        {
            command.env_remove(key);
        }
    }
    let output = command
        .arg("--help")
        .output()
        .context("Could not run bundled Wineglass help")?;
    let text = String::from_utf8_lossy(&output.stdout);
    ensure!(
        output.status.success() && text.contains("wineglass run"),
        "Bundled Wineglass help check failed"
    );
    println!("Wineglass bundled runtime verified");
    Ok(())
}

#[cfg(not(feature = "bundled-runtime"))]
pub fn verify_bundle() -> Result<()> {
    anyhow::bail!("This is a development launcher without a bound runtime")
}

fn development_override(path: Option<PathBuf>) -> Option<PathBuf> {
    // Older launch shortcuts may still pass --runtime. A package always
    // uses its own verified runtime and needs no notice about that choice.
    if cfg!(feature = "bundled-runtime") {
        None
    } else {
        path
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_development_launchers_honor_old_runtime_overrides() {
        let path = PathBuf::from("legacy-runtime.exe");
        let selected = development_override(Some(path.clone()));
        if cfg!(feature = "bundled-runtime") {
            assert_eq!(selected, None);
        } else {
            assert_eq!(selected, Some(path));
        }
    }
}
