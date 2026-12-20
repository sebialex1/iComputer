#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]
mod console_close;
mod distribution;
mod icons;
mod log_console;
mod native;
mod settings;
mod ui;

use anyhow::{Context, Result};
use std::path::PathBuf;
use wineglass_launcher::{read_ipa, LogTarget, Preferences};

fn run() -> Result<()> {
    let mut args = std::env::args_os().skip(1).peekable();
    if args.peek().is_some_and(|a| a == "--verify-bundle") {
        args.next();
        anyhow::ensure!(args.next().is_none(), "--verify-bundle takes no arguments");
        return distribution::verify_bundle();
    }
    if args.peek().is_some_and(|a| a == "--log-view") {
        args.next();
        let target = args
            .next()
            .and_then(|v| v.to_str().and_then(LogTarget::decode))
            .context("Invalid Wineglass log target")?;
        let close_link = args
            .next()
            .map(|arg| {
                arg.into_string()
                    .map_err(|_| anyhow::anyhow!("Invalid game close link"))
            })
            .transpose()?;
        anyhow::ensure!(
            args.next().is_none(),
            "Expected a log target and optional close link"
        );
        return log_console::run(target, close_link.as_deref());
    }
    let mut runtime = None;
    let mut ipa = None;
    let mut capture = None;
    let mut large = false;
    let mut inspect = None;
    let mut profile = None;
    while let Some(arg) = args.next() {
        let path = PathBuf::from(
            args.next()
                .context("Expected a file or directory after the option")?,
        );
        match arg.to_str() {
            Some("--runtime") => runtime = Some(path),
            Some("--ipa") => ipa = Some(path),
            Some("--capture") => capture = Some(path),
            Some("--capture-large") => {
                capture = Some(path);
                large = true;
            }
            Some("--inspect-ipa") => inspect = Some(path),
            Some("--profile") => profile = Some(path),
            _ => anyhow::bail!("Use --runtime EXE --ipa FILE [--profile JSON]"),
        }
    }
    if let Some(path) = inspect {
        let app = read_ipa(&path)?;
        println!(
            "{} | {} | {} | icon={:?}",
            app.name,
            app.id,
            app.version,
            app.icon.map(|i| (i.width, i.height))
        );
        return Ok(());
    }
    let exe = std::env::current_exe()?;
    let runtime = distribution::resolve(&exe, runtime)?;
    let settings = if capture.is_none() {
        Some(match profile {
            Some(path) => path,
            None => Preferences::file_path()?,
        })
    } else {
        None
    };
    let mut app = ui::Launcher::new(settings, runtime, ipa);
    if let Some(dir) = capture {
        native::capture(&mut app, &dir, large)?;
    } else {
        native::run(app)?;
    }
    Ok(())
}

fn main() -> std::process::ExitCode {
    let offscreen = std::env::args_os().any(|a| {
        a == "--capture" || a == "--capture-large" || a == "--inspect-ipa" || a == "--verify-bundle"
    });
    if !offscreen {
        std::panic::set_hook(Box::new(|_| record_failure("Unexpected launcher panic")));
    }
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e:#}");
            if !offscreen {
                record_failure("Launcher startup failed; check the error dialog");
            }
            #[cfg(windows)]
            if !std::env::args_os().any(|a| {
                a == "--capture"
                    || a == "--capture-large"
                    || a == "--inspect-ipa"
                    || a == "--verify-bundle"
            }) {
                rfd::MessageDialog::new()
                    .set_title(wineglass_launcher::BUILD_TITLE)
                    .set_description(format!("{e:#}"))
                    .show();
            }
            std::process::ExitCode::FAILURE
        }
    }
}
fn record_failure(kind: &str) {
    use std::io::Write;
    let Some(app) = directories::ProjectDirs::from("", "Wineglass", "Launcher") else {
        return;
    };
    let dir = app.data_local_dir();
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let path = dir.join("launcher-failure.log");
    // All call sites supply fixed descriptions; no IPA path, host rules or telemetry.
    if let Ok(mut file) = std::fs::File::create(path) {
        let unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let _ = writeln!(file, "{unix} | {kind}");
    }
}
