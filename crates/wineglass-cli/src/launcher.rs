use anyhow::{Context, Result};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, ExitCode},
    time::{SystemTime, UNIX_EPOCH},
};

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
    writeln!(
        log,
        "Wineglass {} {} {}",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    )?;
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
