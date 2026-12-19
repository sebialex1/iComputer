use std::{
    fs,
    path::PathBuf,
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};
use wineglass_launcher::{LaunchPlan, Preferences};

fn isolated_dir() -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "wineglass-fake-child-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&path).unwrap();
    path
}

#[test]
fn fake_runtime_receives_only_typed_settings_and_one_quoted_ipa() {
    let dir = isolated_dir();
    let exe = dir.join(if cfg!(windows) {
        "capture.exe"
    } else {
        "capture"
    });
    let source = dir.join("capture.rs");
    fs::write(
        &source,
        r#"
        fn main(){
            for a in std::env::args_os().skip(1){println!("arg:{}",a.to_string_lossy());}
            for (k,v) in std::env::vars(){
                if k.to_ascii_uppercase().starts_with("WINEGLASS_"){println!("env:{k}={v}");}
            }
        }
    "#,
    )
    .unwrap();
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let compiled = Command::new(rustc)
        .arg(&source)
        .arg("-o")
        .arg(&exe)
        .output()
        .unwrap();
    assert!(
        compiled.status.success(),
        "{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    let ipa = dir.join("Some Game & more!.ipa");
    fs::write(&ipa, b"not loaded by the fake runtime").unwrap();
    let options = Preferences {
        window_scale: 125,
        vsync: false,
        status: false,
        clock24: false,
        audio: true,
        wasapi: true,
        startup_steps: Some(150_000_000),
        ..Preferences::default()
    };
    let stale = "WINEGLASS_FAKE_STALE_PROBE";
    std::env::set_var(stale, "must not reach the child");
    let captured = LaunchPlan::new(&exe, &ipa, &options)
        .unwrap()
        .command()
        .output();
    std::env::remove_var(stale);
    let captured = captured.unwrap();
    assert!(captured.status.success());
    let output = String::from_utf8(captured.stdout).unwrap();
    let lines = output.lines().collect::<Vec<_>>();
    let argv: Vec<_> = lines
        .iter()
        .copied()
        .filter(|l| l.starts_with("arg:"))
        .collect();
    assert_eq!(
        argv,
        [format!("arg:{}", ipa.canonicalize().unwrap().display())]
    );
    for expected in [
        "WINEGLASS_WINDOW_SCALE=125",
        "WINEGLASS_VSYNC=0",
        "WINEGLASS_STATUS_BAR=0",
        "WINEGLASS_CLOCK_24H=0",
        "WINEGLASS_ENABLE_AUDIO=1",
        "WINEGLASS_OFFLINE=1",
        "WINEGLASS_STARTUP_STEP_LIMIT=150000000",
        "WINEGLASS_GUEST_SCALE=2",
    ] {
        assert!(
            lines.contains(&format!("env:{expected}").as_str()),
            "{output}"
        );
    }
    if cfg!(windows) {
        assert!(
            lines.contains(&"env:WINEGLASS_AUDIO_BACKEND=wasapi"),
            "{output}"
        );
    }
    assert!(!output.contains(stale), "{output}");
    let budget = "WINEGLASS_STARTUP_STEP_LIMIT";
    std::env::set_var(budget, "199");
    let default = LaunchPlan::new(&exe, &ipa, &Preferences::default())
        .unwrap()
        .command()
        .output();
    std::env::remove_var(budget);
    assert!(!String::from_utf8(default.unwrap().stdout)
        .unwrap()
        .contains(budget));
    let invalid = Preferences {
        startup_steps: Some(200_000_001),
        ..Preferences::default()
    };
    assert!(LaunchPlan::new(&exe, &ipa, &invalid).is_err());
    for file in [ipa, exe, source] {
        fs::remove_file(file).unwrap();
    }
    // The Windows linker can emit a PDB next to the fake runtime.
    let pdb = dir.join("capture.pdb");
    if pdb.exists() {
        fs::remove_file(pdb).unwrap();
    }
    fs::remove_dir(dir).unwrap();
}
