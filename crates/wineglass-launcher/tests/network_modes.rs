use std::{
    fs,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};
use wineglass_launcher::{LaunchPlan, NetworkMode, Preferences};

fn scratch() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "wineglass-network-mode-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&dir).unwrap();
    dir
}

#[test]
fn legacy_online_never_migrates_to_all_hosts() {
    let dir = scratch();
    let path = dir.join("prefs.json");
    for (saved, mode) in [
        (
            r#"{"online":false,"public_hosts":["game.example.com"]}"#,
            NetworkMode::Offline,
        ),
        (
            r#"{"online":true,"public_hosts":["game.example.com"]}"#,
            NetworkMode::ApprovedHosts,
        ),
        (
            r#"{"public_hosts":["game.example.com"]}"#,
            NetworkMode::Offline,
        ),
        (
            r#"{"network_mode":"all_public_hosts","online":false,"public_hosts":["game.example.com"]}"#,
            NetworkMode::Offline,
        ),
    ] {
        fs::write(&path, saved).unwrap();
        let prefs = Preferences::load(&path).unwrap();
        assert_eq!(prefs.network_mode, mode);
        assert_eq!(prefs.public_hosts, ["game.example.com"]);
    }
    for malformed in [
        r#"{"online":"true"}"#,
        r#"{"network_mode":"all"}"#,
        r#"{"online":true,"online":false}"#,
        r#"{"network_mode":null}"#,
    ] {
        fs::write(&path, malformed).unwrap();
        assert!(Preferences::load(&path).is_err());
    }
    let saved = Preferences {
        network_mode: NetworkMode::AllPublicHosts,
        public_hosts: vec!["game.example.com".into()],
        ..Preferences::default()
    };
    saved.save(&path).unwrap();
    assert_eq!(Preferences::load(&path).unwrap(), saved);
    assert!(!fs::read_to_string(&path).unwrap().contains("\"online\""));
    fs::remove_file(path).unwrap();
    fs::remove_dir(dir).unwrap();
}

#[test]
fn modes_produce_exactly_one_network_policy_and_remove_inherited_settings() {
    let dir = scratch();
    let ipa = dir.join("My App.ipa");
    fs::write(&ipa, b"not read by fake runner").unwrap();
    let runner = std::env::current_exe().unwrap();
    let mut prefs = Preferences {
        public_hosts: vec!["game.example.com:80".into()],
        ..Preferences::default()
    };
    std::env::set_var("WINEGLASS_OFFLINE", "1");
    for (mode, flags, offline) in [
        (NetworkMode::Offline, vec![], true),
        (
            NetworkMode::ApprovedHosts,
            vec!["--allow-public-host=game.example.com:80"],
            false,
        ),
        (
            NetworkMode::AllPublicHosts,
            vec!["--allow-all-public-hosts"],
            false,
        ),
    ] {
        prefs.network_mode = mode;
        let plan = LaunchPlan::new(&runner, &ipa, &prefs).unwrap();
        let command = plan.command();
        assert_eq!(
            command
                .get_args()
                .skip(1)
                .map(|a| a.to_str().unwrap())
                .collect::<Vec<_>>(),
            flags
        );
        let marker = command
            .get_envs()
            .find(|(k, _)| *k == "WINEGLASS_OFFLINE")
            .unwrap()
            .1;
        assert_eq!(marker.map(|v| v.to_str().unwrap()), offline.then_some("1"));
        assert_eq!(prefs.public_hosts, ["game.example.com:80"]);
    }
    std::env::remove_var("WINEGLASS_OFFLINE");
    fs::remove_file(ipa).unwrap();
    fs::remove_dir(dir).unwrap();
}
