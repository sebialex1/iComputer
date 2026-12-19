use std::{fs, io::Write};
use wineglass_launcher::{LogTail, LogTarget, Preferences};

#[test]
fn log_console_defaults_on_and_off_survives_reload() {
    let dir = std::env::temp_dir().join(format!("wineglass-logs-pref-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let path = dir.join("prefs.json");
    assert!(Preferences::load(&path).unwrap().game_log_console);
    assert!(LogTarget::enabled(true, 42, std::time::SystemTime::now()).is_some());
    assert!(LogTarget::enabled(false, 42, std::time::SystemTime::now()).is_none());
    let prefs = Preferences {
        game_log_console: false,
        ..Preferences::default()
    };
    prefs.save(&path).unwrap();
    assert!(!Preferences::load(&path).unwrap().game_log_console);
    fs::remove_file(path).unwrap();
    fs::remove_dir(dir).unwrap();
}

#[test]
fn waits_for_exact_fresh_pid_log_then_reads_delayed_output_and_exit() {
    let dir = std::env::temp_dir().join(format!("wineglass-logs-tail-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    for (name, data) in [
        ("launch-99-42.log", "stale"),
        ("launch-101-43.log", "other process"),
        ("launch-1234567-42.log", "reused PID"),
    ] {
        fs::write(dir.join(name), data).unwrap();
    }
    let mut tail = LogTail::new(LogTarget {
        pid: 42,
        started_ms: 100,
    });
    assert!(tail.poll(&dir).unwrap().is_empty());
    let path = dir.join("launch-120-42.log");
    let mut file = fs::File::create(&path).unwrap();
    file.write_all(b"Wineglass opened\n").unwrap();
    assert_eq!(tail.poll(&dir).unwrap(), "Wineglass opened\n");
    assert!(tail.poll(&dir).unwrap().is_empty());
    file.write_all(b"late update\nWorker exit code: 0\n")
        .unwrap();
    assert_eq!(
        tail.poll(&dir).unwrap(),
        "late update\nWorker exit code: 0\n"
    );
    assert!(tail.worker_finished());
    file.write_all(b"\x1b]0;title\x07text\x1b[31").unwrap();
    assert_eq!(tail.poll(&dir).unwrap(), "text");
    file.write_all(b"m[visible]\x00\r\n").unwrap();
    assert_eq!(tail.poll(&dir).unwrap(), "[visible]\n");
    drop(file);
    for f in fs::read_dir(&dir).unwrap() {
        fs::remove_file(f.unwrap().path()).unwrap();
    }
    fs::remove_dir(dir).unwrap();
}
