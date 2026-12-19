//! Bundle contents stay in memory. Archive paths are never used as host paths.
use anyhow::{bail, ensure, Context, Result};
use std::{
    collections::BTreeMap,
    fs,
    io::{Cursor, Read},
    path::Path,
};
use wineglass_frameworks::AppContainer;

type Files = BTreeMap<String, Vec<u8>>;
const LIMIT: u64 = 512 * 1024 * 1024;

fn insert(files: &mut Files, name: &str, reader: impl Read, budget: &mut u64) -> Result<()> {
    ensure!(
        files.len() < 50000
            && name.len() < 4096
            && !name.contains(['\\', ':', '\0'])
            && name.split('/').all(|c| !matches!(c, "" | "." | "..")),
        "unsafe or excessive bundle entry {name:?}"
    );
    let mut bytes = Vec::new();
    reader.take(*budget + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= *budget,
        "bundle exceeds 512 MiB in-memory limit"
    );
    *budget -= bytes.len() as u64;
    ensure!(
        files.insert(name.into(), bytes).is_none(),
        "duplicate entry {name}"
    );
    Ok(())
}

fn directory(root: &Path) -> Result<Files> {
    let mut pending = vec![root.to_owned()];
    let mut files = Files::new();
    let mut budget = LIMIT;
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let ty = entry.file_type()?;
            let path = entry.path();
            if ty.is_dir() {
                pending.push(path);
                continue;
            }
            ensure!(
                ty.is_file(),
                "unsupported link or special file {}",
                path.display()
            );
            let name = path
                .strip_prefix(root)?
                .to_str()
                .context("non-UTF8 path")?
                .replace(std::path::MAIN_SEPARATOR, "/");
            insert(&mut files, &name, fs::File::open(path)?, &mut budget)?;
        }
    }
    Ok(files)
}

fn archive(reader: impl Read + std::io::Seek) -> Result<Files> {
    let mut zip = zip::ZipArchive::new(reader).context("invalid IPA zip")?;
    let mut roots = zip.file_names().filter_map(|n| {
        let mut parts = n.strip_prefix("Payload/")?.split('/');
        let app = parts.next()?;
        (app.ends_with(".app") && parts.next() == Some("Info.plist") && parts.next().is_none())
            .then(|| format!("Payload/{app}/"))
    });
    let prefix = roots
        .next()
        .context("missing Payload/<App>.app/Info.plist")?;
    ensure!(roots.next().is_none(), "ambiguous IPA with multiple apps");
    drop(roots);
    let mut files = Files::new();
    let mut budget = LIMIT;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i)?;
        if entry.is_dir() {
            continue;
        }
        let Some(name) = entry.name().strip_prefix(&prefix).map(str::to_owned) else {
            continue;
        };
        ensure!(!entry.is_symlink(), "unsupported IPA symlink {name}");
        insert(&mut files, &name, &mut entry, &mut budget)?;
    }
    Ok(files)
}

fn image(bytes: &[u8], kind: u32) -> Result<wineglass_macho::MachO> {
    let m = wineglass_macho::parse(bytes)?;
    ensure!(
        m.platform == Some(2),
        "expected iphoneos (platform 2), found {:?}",
        m.platform
    );
    ensure!(
        m.file_type == kind,
        "wrong Mach-O file type {}, expected {kind}",
        m.file_type
    );
    Ok(m)
}

fn info(bytes: &[u8]) -> Result<(String, String, bool, bool)> {
    let plist = plist::Value::from_reader(Cursor::new(bytes))?;
    let d = plist
        .as_dictionary()
        .context("Info.plist must be a dictionary")?;
    let field = |key: &str| {
        d.get(key)
            .and_then(|v| v.as_string())
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .with_context(|| format!("missing {key}"))
    };
    let id = field("CFBundleIdentifier")?;
    ensure!(id.len()<=200 && id.split('.').all(|s|!s.is_empty() && s.bytes().all(|b|b.is_ascii_alphanumeric() || b==b'-')),"unsafe CFBundleIdentifier");
    let exe = field("CFBundleExecutable")?;
    ensure!(
        !exe.contains(['/', '\\', ':']) && !matches!(exe.as_str(), "." | ".."),
        "invalid CFBundleExecutable"
    );
    if let Some(platforms) = d.get("CFBundleSupportedPlatforms") {
        ensure!(
            platforms
                .as_array()
                .is_some_and(|a| a.iter().any(|v| v.as_string() == Some("iPhoneOS"))),
            "Info.plist does not support iPhoneOS"
        );
    }
    let first = d
        .get("UIInterfaceOrientation")
        .and_then(|v| v.as_string())
        .or_else(|| {
            d.get("UISupportedInterfaceOrientations")?
                .as_array()?
                .first()?
                .as_string()
        });
    let landscape = first.is_some_and(|s| s.starts_with("UIInterfaceOrientationLandscape"));
    let hidden = d
        .get("UIStatusBarHidden")
        .and_then(|v| v.as_boolean())
        .unwrap_or(false);
    Ok((id, exe, landscape, hidden))
}

fn inspect_resources(
    files: &Files,
    verbose_assets: bool,
    mut log: impl FnMut(std::fmt::Arguments<'_>),
) -> Result<()> {
    let mut indexed = 0;
    for (name, data) in files {
        if name.ends_with(".dylib")
            || name
                .rsplit_once(".framework/")
                .is_some_and(|(base, leaf)| base.rsplit('/').next() == Some(leaf))
        {
            image(data, 6).with_context(|| format!("embedded library {name}"))?;
            log(format_args!(
                "[bundle] validated embedded library {name}, dynamic linking unsupported"
            ));
        }
        if name.contains(".storyboardc/")
            || matches!(
                name.rsplit('.').next(),
                Some(
                    "car"
                        | "xcassets"
                        | "storyboard"
                        | "xib"
                        | "nib"
                        | "png"
                        | "jpg"
                        | "jpeg"
                        | "heic"
                )
            )
        {
            indexed += 1;
            if verbose_assets {
                log(format_args!(
                    "[bundle] resource indexed (decoding not checked): {name:?}"
                ));
            }
        }
    }
    if indexed != 0 {
        log(format_args!(
            "[bundle] indexed {indexed} image/UI resource entries (decoding not checked)"
        ));
    }
    Ok(())
}

pub fn load(path: &Path) -> Result<(Vec<u8>, Option<AppContainer>)> {
    let mut files = match path
        .extension()
        .and_then(|v| v.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "ipa" => archive(fs::File::open(path)?)?,
        "app" => directory(path)?,
        _ => return Ok((fs::read(path)?, None)),
    };
    let (id, exe, landscape, hidden) =
        info(files.get("Info.plist").context("missing Info.plist")?)?;
    let bytes = files
        .remove(&exe)
        .with_context(|| format!("missing executable {exe}"))?;
    let main = image(&bytes, 2).with_context(|| exe.clone())?;
    let verbose_assets =
        std::env::var_os("WINEGLASS_VERBOSE_ASSETS").is_some_and(|value| value == "1");
    inspect_resources(&files, verbose_assets, |line| eprintln!("{line}"))?;
    for lib in &main.libraries {
        if let Some(rel) = lib
            .strip_prefix("@rpath/")
            .map(|v| format!("Frameworks/{v}"))
            .or_else(|| lib.strip_prefix("@executable_path/").map(String::from))
        {
            if files.contains_key(&rel) {
                bail!("unsupported embedded dynamic link {lib}")
            }
            if !lib.starts_with("@rpath/libswift") {
                bail!("missing framework or dylib {lib}")
            }
        }
    }
    let base = directories::ProjectDirs::from("", "Wineglass", "Wineglass")
        .context("no user data directory")?;
    let root = base
        .data_local_dir()
        .join("containers")
        .join(format!("app-{id}"));
    for sub in ["Documents", "Library", "Library/Preferences", "tmp"] {
        fs::create_dir_all(root.join(sub))?;
    }
    eprintln!(
        "[bundle] {id} / {exe}, {} resources, container {}",
        files.len(),
        root.display()
    );
    Ok((
        bytes,
        Some(AppContainer {
            id,
            root,
            files,
            landscape,
            hidden,
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    fn ipa(entries: &[&str]) -> Cursor<Vec<u8>> {
        let mut z = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for name in entries {
            z.start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            z.write_all(b"test").unwrap();
        }
        z.finish().unwrap()
    }
    #[test]
    fn ipa_scope() {
        let files = archive(ipa(&[
            "Payload/Test.app/Info.plist",
            "Payload/Test.app/en.lproj/text",
            "Other/ignored",
        ]))
        .unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files["en.lproj/text"], b"test");
        assert!(archive(ipa(&[
            "Payload/Test.app/Info.plist",
            "Payload/Test.app/../escape"
        ]))
        .is_err());
        assert!(archive(ipa(&[
            "Payload/Test.app/Info.plist",
            "Payload/Other.app/Info.plist"
        ]))
        .is_err());
        assert!(archive(ipa(&["Info.plist"])).is_err());
    }
    #[test]
    fn plist_paths() {
        for (id, exe, ok) in [
            ("org.test.App", "Run", true),
            ("../app", "Run", false),
            ("org.test", "../Run", false),
        ] {
            let mut d = plist::Dictionary::new();
            d.insert("CFBundleIdentifier".into(), id.into());
            d.insert("CFBundleExecutable".into(), exe.into());
            let mut b = Vec::new();
            plist::Value::Dictionary(d)
                .to_writer_binary(&mut b)
                .unwrap();
            assert_eq!(info(&b).is_ok(), ok);
        }
    }
    #[test]
    fn asset_index_default_reports_one_count_without_per_asset_names() {
        let mut files = Files::new();
        for n in 0..3123 {
            files.insert(format!("assets/test-{n:04}.png"), vec![1, 2]);
        }
        files.insert("Main.storyboardc/TestView".into(), vec![3]);
        files.insert("Sound.ogg".into(), vec![4]);
        let mut lines = Vec::new();
        inspect_resources(&files, false, |line| lines.push(line.to_string())).unwrap();
        assert_eq!(lines.len(), 1, "routine per-resource lines must be quiet");
        assert_eq!(
            lines[0],
            "[bundle] indexed 3124 image/UI resource entries (decoding not checked)"
        );
        assert_eq!(files.len(), 3125);
        assert_eq!(files["assets/test-0520.png"], [1, 2]);
        assert_eq!(files["Sound.ogg"], [4]);
    }

    #[test]
    fn asset_index_verbose_details_and_embedded_library_warnings_stay_available() {
        let dylib = [
            0xfeedfacfu32,
            0x0100000c,
            0,
            6,
            1,
            24,
            0,
            0,
            0x32,
            24,
            2,
            0,
            0,
            0,
        ]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
        let mut files = Files::from([
            ("Frameworks/Test.dylib".into(), dylib),
            ("assets/example.png".into(), vec![1]),
        ]);
        let warning = "[bundle] validated embedded library Frameworks/Test.dylib, dynamic linking unsupported";
        let summary = "[bundle] indexed 1 image/UI resource entries (decoding not checked)";
        let mut log = Vec::new();
        inspect_resources(&files, false, |line| log.push(line.to_string())).unwrap();
        assert_eq!(log, [warning, summary]);

        log.clear();
        inspect_resources(&files, true, |line| log.push(line.to_string())).unwrap();
        assert_eq!(
            log,
            [
                warning,
                "[bundle] resource indexed (decoding not checked): \"assets/example.png\"",
                summary,
            ]
        );

        files.insert("Frameworks/Broken.dylib".into(), vec![0]);
        for verbose in [false, true] {
            let error = inspect_resources(&files, verbose, |_| {}).unwrap_err();
            assert_eq!(
                error.to_string(),
                "embedded library Frameworks/Broken.dylib"
            );
        }
    }

    #[test]
    fn require_device_build() {
        for platform in [2u32, 7, 1] {
            let bytes: Vec<_> = [
                0xfeedfacf, 0x0100000c, 0, 2, 1, 24, 0, 0, 0x32, 24, platform, 0, 0, 0,
            ]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
            assert_eq!(image(&bytes, 2).is_ok(), platform == 2);
        }
    }
}
