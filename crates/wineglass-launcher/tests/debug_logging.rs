use std::{
    collections::BTreeMap,
    fs,
    time::{SystemTime, UNIX_EPOCH},
};
use wineglass_launcher::{LaunchPlan, NetworkMode, Preferences};

const EXPECTED: &[&str] = &[
    "WINEGLASS_GLES_PRESENT_SUMMARY",
    "WINEGLASS_RESOURCE_PHASE_TRACE",
    "WINEGLASS_HOST_FRAME_TRACE",
    "WINEGLASS_FRAME_STUTTER_TRACE",
    "WINEGLASS_AUDIO_TRACE",
    "WINEGLASS_GUEST_NETWORK_TRACE",
];
const NEVER_FORWARD: &[&str] = &[
    "WINEGLASS_VERBOSE_ASSETS",
    "WINEGLASS_GUEST_STAGE_TRACE",
    "WINEGLASS_TRACE",
    "WINEGLASS_AUDIO_QUEUE_TRACE",
    "WINEGLASS_STARTUP_STEP_LIMIT",
];

#[test]
fn diagnostics_are_off_by_default_and_independent_of_console_and_network() {
    let dir = std::env::temp_dir().join(format!(
        "wineglass-log-settings-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&dir).unwrap();
    let path = dir.join("prefs.json");
    fs::write(
        &path,
        br#"{"online":true,"public_hosts":["game.example.com"]}"#,
    )
    .unwrap();
    let mut prefs = Preferences::load(&path).unwrap();
    assert!(!prefs.debug_logging);
    assert!(prefs.game_log_console);
    assert_eq!(prefs.network_mode, NetworkMode::ApprovedHosts);
    let ipa = dir.join("fixture.ipa");
    fs::write(&ipa, b"not executed or read").unwrap();
    let runner = std::env::current_exe().unwrap();
    for key in EXPECTED.iter().chain(NEVER_FORWARD) {
        std::env::set_var(key, "inherited");
    }
    for (debug_logging, game_log_console) in
        [(false, true), (true, true), (false, false), (true, false)]
    {
        prefs.debug_logging = debug_logging;
        prefs.game_log_console = game_log_console;
        let plan = LaunchPlan::new(&runner, &ipa, &prefs).unwrap();
        assert_eq!(plan.arguments()[1], "--allow-public-host=game.example.com");
        assert_eq!(plan.arguments().len(), 2);
        let command = plan.command();
        let actual: BTreeMap<_, _> = command
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_str()?, v.and_then(|v| v.to_str()))))
            .collect();
        for key in EXPECTED {
            assert_eq!(actual.get(key), Some(&debug_logging.then_some("1")));
        }
        for key in NEVER_FORWARD {
            assert_eq!(actual.get(key), Some(&None));
        }
        let count = actual
            .iter()
            .filter(|(k, v)| EXPECTED.contains(k) && v.is_some())
            .count();
        assert_eq!(count, if debug_logging { EXPECTED.len() } else { 0 });
        prefs.save(&path).unwrap();
        let reloaded = Preferences::load(&path).unwrap();
        assert_eq!(reloaded, prefs);
        assert_eq!(reloaded.game_log_console, game_log_console);
    }
    for key in EXPECTED.iter().chain(NEVER_FORWARD) {
        std::env::remove_var(key);
    }
    fs::remove_file(ipa).unwrap();
    fs::remove_file(path).unwrap();
    fs::remove_dir(dir).unwrap();
}
