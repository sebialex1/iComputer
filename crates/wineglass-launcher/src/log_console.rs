use anyhow::{Context, Result};
use wineglass_launcher::LogTarget;
#[cfg(any(windows, target_os = "linux", test))]
#[path = "log_console_filter.rs"]
mod filter;
#[cfg(any(target_os = "linux", test))]
#[path = "log_console_view.rs"]
mod view;

#[cfg(windows)]
pub fn open(target: LogTarget, link: Option<&str>) -> Result<()> {
    use std::os::windows::process::CommandExt;
    let mut command = std::process::Command::new(std::env::current_exe()?);
    // Viewer allocates its own console after startup; it cannot inherit one.
    command.creation_flags(0x0000_0008); // DETACHED_PROCESS
    command.arg("--log-view").arg(target.encode());
    if let Some(link) = link {
        command.arg(link);
    }
    command
        .spawn()
        .context("Could not start the Wineglass log viewer")?;
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn open(target: LogTarget, _: Option<&str>) -> Result<()> {
    use std::process::{Command, Stdio};
    // Spawn a sibling viewer with a fixed session token, never a shell or a
    // user-configured terminal command. Reap it without blocking the launcher.
    let mut child = Command::new(std::env::current_exe()?)
        .arg("--log-view")
        .arg(target.encode())
        .stdin(Stdio::null())
        .spawn()
        .context("Could not start the Wineglass log viewer")?;
    std::thread::Builder::new()
        .name("log-view-reaper".into())
        .spawn(move || {
            let _ = child.wait();
        })
        .context("Could not watch the Wineglass log viewer")?;
    Ok(())
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn open(_: LogTarget, _: Option<&str>) -> Result<()> {
    Ok(())
}

#[cfg(windows)]
pub fn run(target: LogTarget, link: Option<&str>) -> Result<()> {
    use anyhow::ensure;
    use std::{
        ffi::c_void,
        io, thread,
        time::{Duration, Instant},
    };
    use wineglass_launcher::LogTail;

    type Handle = isize;
    #[link(name = "kernel32")]
    extern "system" {
        fn AllocConsole() -> i32;
        fn SetConsoleTitleW(title: *const u16) -> i32;
        fn GetStdHandle(kind: u32) -> Handle;
        fn SetConsoleMode(handle: Handle, mode: u32) -> i32;
        fn WriteConsoleW(
            handle: Handle,
            text: *const u16,
            count: u32,
            written: *mut u32,
            reserved: *mut c_void,
        ) -> i32;
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
        fn CloseHandle(handle: Handle) -> i32;
        fn WaitForSingleObject(handle: Handle, ms: u32) -> u32;
    }

    struct Process(Handle);
    impl Drop for Process {
        fn drop(&mut self) {
            if self.0 != 0 {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    fn emit(handle: Handle, text: &str) -> io::Result<()> {
        let mut wide = Vec::with_capacity(text.len());
        for ch in text.chars() {
            if ch == '\n' {
                wide.push(u16::from(b'\r'));
            }
            let mut utf = [0; 2];
            wide.extend_from_slice(ch.encode_utf16(&mut utf));
        }
        let text = wide;
        let mut start = 0;
        while start < text.len() {
            let mut written = 0;
            let count = (text.len() - start).min(16 * 1024);
            let result = unsafe {
                WriteConsoleW(
                    handle,
                    text[start..].as_ptr(),
                    count as u32,
                    &mut written,
                    std::ptr::null_mut(),
                )
            };
            if result == 0 || written == 0 {
                return Err(io::Error::last_os_error());
            }
            start += written as usize;
        }
        Ok(())
    }

    if unsafe { AllocConsole() } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    let link_armed = link.is_some_and(|name| crate::console_close::arm_viewer(name).is_ok());
    let title: Vec<u16> = "Wineglass Game Log\0".encode_utf16().collect();
    let output = unsafe {
        SetConsoleTitleW(title.as_ptr());
        GetStdHandle((-11_i32) as u32)
    };
    ensure!(output != 0 && output != -1, "Could not open console output");
    // Process CR/LF and wrap only. Virtual-terminal interpretation is disabled.
    unsafe {
        SetConsoleMode(output, 0x0001 | 0x0002);
    }
    let process = Process(unsafe { OpenProcess(0x0010_0000, 0, target.pid) }); // SYNCHRONIZE only.
    let paths = directories::ProjectDirs::from("", "Wineglass", "Wineglass")
        .context("No Wineglass logs directory")?;
    let dir = paths.data_local_dir().join("logs");
    emit(
        output,
        if link_armed {
            "Wineglass game log (read-only). Closing this console requests a normal game exit.\n\n"
        } else {
            "Wineglass game log (read-only). Game close link not available.\n\n"
        },
    )?;
    let mut tail = LogTail::new(target);
    let waited = Instant::now();
    let mut display = filter::ConsoleFilter::default();
    loop {
        let lines = match tail.poll(&dir) {
            Ok(lines) => lines,
            Err(e) => {
                emit(output, &display.finish())?;
                emit(
                    output,
                    &format!("\nUnable to read this launch's local log: {}.\n", e.kind()),
                )?;
                break;
            }
        };
        emit(output, &display.push(&lines))?;
        let exited = process.0 != 0 && unsafe { WaitForSingleObject(process.0, 0) } == 0;
        if tail.drained()
            && (exited
                || (process.0 == 0
                    && (waited.elapsed() > Duration::from_secs(30) || tail.worker_finished())))
        {
            emit(output, &display.finish())?;
            emit(
                output,
                "\nWineglass exited or is no longer available. You can close this window.\n",
            )?;
            break;
        }
        if !tail.attached() && waited.elapsed() > Duration::from_secs(30) {
            emit(
                output,
                "\nNo log created for this launch. You can close this window.\n",
            )?;
            break;
        }
        thread::sleep(Duration::from_millis(if lines.is_empty() {
            200
        } else {
            30
        }));
    }
    // Keep the final tail available. Closing the console terminates this viewer only.
    loop {
        thread::park();
    }
}

#[cfg(target_os = "linux")]
pub fn run(target: LogTarget, link: Option<&str>) -> Result<()> {
    anyhow::ensure!(link.is_none(), "Close links are not supported on Linux");
    let paths = directories::ProjectDirs::from("", "Wineglass", "Wineglass")
        .context("No Wineglass logs directory")?;
    let mut view = view::LogView::new(
        paths.data_local_dir().join("logs"),
        target,
        std::time::Instant::now(),
    );
    crate::native::run_window(crate::native::WindowKind::GameLog, move |ctx, _| {
        view.paint(ctx);
        Default::default()
    })
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn run(_: LogTarget, _: Option<&str>) -> Result<()> {
    anyhow::bail!("The separate game log window is not supported on this platform")
}
