use std::{fs, path::PathBuf};
use wineglass_launcher::{LaunchPlan, NetworkMode, Preferences};

fn temp_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "wineglass-launcher-tests-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&dir).unwrap();
    dir
}

#[test]
fn settings_control_a_safe_child_process() {
    let dir = temp_dir();
    let ipa = dir.join("Geometry Dash & test.ipa");
    fs::write(&ipa, b"fixture not opened by runtime").unwrap();
    let process = std::env::current_exe().unwrap();
    let offline = LaunchPlan::new(&process, &ipa, &Preferences::default()).unwrap();
    let live = Preferences {
        audio: false,
        high_density: false,
        screen: "720x405".into(),
        public_hosts: vec!["example.com".into()],
        network_mode: NetworkMode::ApprovedHosts,
        maximized: true,
        ..Preferences::default()
    };
    let config_file = dir.join("launcher.json");
    live.save(&config_file).unwrap();
    assert_eq!(Preferences::load(&config_file).unwrap(), live);
    let enabled = LaunchPlan::new(&process, &ipa, &live).unwrap();
    assert_eq!(
        offline.arguments(),
        &[ipa.canonicalize().unwrap().into_os_string()]
    );
    assert_eq!(enabled.arguments()[1], "--allow-public-host=example.com");
    assert!(offline.environment().contains_key("WINEGLASS_OFFLINE"));
    assert!(offline.environment().contains_key("WINEGLASS_ENABLE_AUDIO"));
    assert!(!enabled.environment().contains_key("WINEGLASS_OFFLINE"));
    assert!(!enabled.environment().contains_key("WINEGLASS_ENABLE_AUDIO"));
    assert_eq!(enabled.environment()["WINEGLASS_GUEST_SCREEN"], "720x405");
    assert_eq!(enabled.environment()["WINEGLASS_WINDOW_MAXIMIZED"], "1");
    assert!(LaunchPlan::new(
        &process,
        &ipa,
        &Preferences {
            network_mode: NetworkMode::ApprovedHosts,
            public_hosts: vec!["localhost".into()],
            ..Preferences::default()
        }
    )
    .is_err());
    fs::remove_file(config_file).unwrap();
    fs::remove_file(ipa).unwrap();
    fs::remove_dir(dir).unwrap();
}
