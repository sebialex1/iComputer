use anyhow::{Context, Result};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, ExitCode},
    time::{SystemTime, UNIX_EPOCH},
};

const DEFAULT_BUILD_ID: &str = "development-unlabelled";
// Cargo tracks the option_env! dependency even when the variable is unset.
const RUNTIME_BUILD_ID: BuildId<'static> =
    BuildId::from_candidate(option_env!("WINEGLASS_RUNTIME_BUILD_ID"));

struct BuildId<'a>(&'a str);

impl<'a> BuildId<'a> {
    const fn from_candidate(candidate: Option<&'a str>) -> Self {
        let Some(tag) = candidate else {
            return Self(DEFAULT_BUILD_ID);
        };
        let bytes = tag.as_bytes();
        if bytes.is_empty() || bytes.len() > 48 {
            return Self(DEFAULT_BUILD_ID);
        }
        let mut i = 0;
        while i < bytes.len() {
            if !matches!(bytes[i], b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-') {
                return Self(DEFAULT_BUILD_ID);
            }
            i += 1;
        }
        Self(tag)
    }
}

pub fn is_bundle(s: &str) -> bool {
    Path::new(s)
        .extension()
        .and_then(|v| v.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("ipa") || ext.eq_ignore_ascii_case("app"))
}

pub fn start(args: &[String], desktop: bool) -> ExitCode {
    match launch(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            if desktop && !args.iter().any(|a| a == "--headless") {
                rfd::MessageDialog::new()
                    .set_title("iComputer")
                    .set_level(rfd::MessageLevel::Error)
                    .set_description(format!("{e:#}"))
                    .show();
            } else {
                eprintln!("{e:#}");
            }
            ExitCode::FAILURE
        }
    }
}

fn launch(args: &[String]) -> Result<()> {
    let mut args = args.to_vec();
    if args.is_empty() {
        let Some(mut path) = rfd::FileDialog::new()
            .set_title("Open an IPA or select Info.plist inside an app")
            .add_filter("iOS app", &["ipa", "plist"])
            .pick_file()
        else {
            return Ok(());
        };
        if path.file_name().is_some_and(|n| n == "Info.plist") {
            path.pop();
        }
        let path = path.to_str().context("Unsupported path encoding")?;
        anyhow::ensure!(
            is_bundle(path),
            "Choose an IPA or the Info.plist inside an .app folder."
        );
        args.push(path.into());
    }
    let base = directories::ProjectDirs::from("", "Wineglass", "Wineglass")
        .context("No user data directory")?;
    let dir = base.data_local_dir().join("logs");
    fs::create_dir_all(&dir)?;
    let path = dir.join(format!(
        "launch-{}-{}.log",
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(),
        std::process::id()
    ));
    let mut log = fs::File::create_new(&path)?;
    write_log_header(&mut log, RUNTIME_BUILD_ID)?;
    eprintln!("Launch log: {}", path.display());
    // Capture diagnostics from every runtime crate, even on a guest crash.
    let mut worker = Command::new(std::env::current_exe()?);
    worker
        .arg("--bundle-worker")
        .args(&args)
        .stderr(log.try_clone()?);
    if !args.iter().any(|a| a == "--headless") {
        worker.stdout(log.try_clone()?);
    }
    let status = worker.status()?;
    writeln!(log, "Worker {status}")?;
    anyhow::ensure!(
        status.success(),
        "Could not run the app. See {}",
        path.display()
    );
    Ok(())
}

fn write_log_header(mut log: impl Write, build_id: BuildId<'_>) -> std::io::Result<()> {
    writeln!(
        log,
        "Wineglass {} {} {} build_id={}",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        build_id.0,
    )
}

#[cfg(test)]
mod tests {
    use super::{write_log_header, BuildId};

    fn assert_build_id(input: Option<&str>, expected: &str) {
        let mut bytes = Vec::new();
        write_log_header(&mut bytes, BuildId::from_candidate(input)).unwrap();
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            format!(
                "Wineglass {} {} {} build_id={expected}\n",
                env!("CARGO_PKG_VERSION"),
                std::env::consts::OS,
                std::env::consts::ARCH,
            )
        );
    }

    #[test]
    fn launcher_header_includes_valid_build_tag_at_its_length_limit() {
        assert_build_id(Some("WG.v1_02-nightly"), "WG.v1_02-nightly");
        let tag = "a".repeat(48);
        assert_build_id(Some(&tag), &tag);
    }

    #[test]
    fn launcher_header_uses_unlabelled_default_for_absent_or_invalid_input() {
        assert_build_id(None, "development-unlabelled");
        let too_long = "x".repeat(49);
        for bad in [
            "",
            " padded ",
            "pro\u{e7}-12",
            "C:\\build",
            "/temp/build",
            "id=test",
            "secret\r\nFake header",
            &too_long,
        ] {
            assert_build_id(Some(bad), "development-unlabelled");
        }
    }
}
