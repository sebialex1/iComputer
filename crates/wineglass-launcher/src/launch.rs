use crate::{NetworkMode, Preferences};
use anyhow::{ensure, Context, Result};
use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    process::{Child, Command},
};

// Aggregate or status-only streams, with their own runtime rate limits.
// Do not forward resource names, command arguments, or raw guest activity.
const DIAGNOSTIC_ENV: [&str; 6] = [
    "WINEGLASS_GLES_PRESENT_SUMMARY",
    "WINEGLASS_RESOURCE_PHASE_TRACE",
    "WINEGLASS_HOST_FRAME_TRACE",
    "WINEGLASS_FRAME_STUTTER_TRACE",
    "WINEGLASS_AUDIO_TRACE",
    "WINEGLASS_GUEST_NETWORK_TRACE",
];

#[derive(Debug)]
pub struct LaunchPlan {
    runtime: PathBuf,
    args: Vec<OsString>,
    env: BTreeMap<&'static str, String>,
}

fn normalize_host(raw: &str) -> Option<String> {
    let (host, port) = match raw.split_once(':') {
        Some((host, digits)) if digits.bytes().all(|b| b.is_ascii_digit()) => {
            (host, Some(digits.parse::<u16>().ok().filter(|&p| p != 0)?))
        }
        Some(_) => return None,
        None => (raw, None),
    };
    let host = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
    let tld = host.rsplit_once('.')?.1;
    if host.len() > 253
        || !tld.bytes().any(|b| b.is_ascii_alphabetic())
        || matches!(
            tld,
            "arpa"
                | "example"
                | "internal"
                | "invalid"
                | "lan"
                | "local"
                | "localhost"
                | "onion"
                | "test"
        )
        || host.split('.').any(|part| {
            part.is_empty()
                || part.len() > 63
                || part.starts_with('-')
                || part.ends_with('-')
                || !part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
    {
        return None;
    }
    Some(match port {
        Some(p) => format!("{host}:{p}"),
        None => host,
    })
}

fn screen_ok(raw: &str) -> bool {
    raw.split_once('x').is_some_and(|(x, y)| {
        [x, y].into_iter().all(|v| {
            (3..=4).contains(&v.len())
                && v.bytes().all(|b| b.is_ascii_digit())
                && v.parse::<u16>().is_ok_and(|n| (240..=2048).contains(&n))
        })
    })
}

impl LaunchPlan {
    pub fn new(runtime: &Path, ipa: &Path, settings: &Preferences) -> Result<Self> {
        let runtime = runtime
            .canonicalize()
            .context("Wineglass runtime executable not found")?;
        ensure!(runtime.is_file(), "Wineglass runtime must be a file");
        let ipa = ipa
            .canonicalize()
            .context("The selected IPA is no longer available")?;
        ensure!(
            ipa.is_file()
                && ipa
                    .extension()
                    .and_then(OsStr::to_str)
                    .is_some_and(|s| s.eq_ignore_ascii_case("ipa")),
            "Select a local IPA file"
        );
        ensure!(
            ipa.to_str().is_some(),
            "The Wineglass runtime needs a Unicode IPA path"
        );
        ensure!(
            screen_ok(&settings.screen),
            "Guest screen must use widthxheight with sides from 240 to 2048"
        );
        let mut args = vec![ipa.into_os_string()];
        let mut env = BTreeMap::from([("WINEGLASS_GUEST_SCREEN", settings.screen.clone())]);
        ensure!(
            (50..=200).contains(&settings.window_scale),
            "Window scale must be 50 to 200 percent"
        );
        let bool_arg = |v| if v { "1".into() } else { "0".into() };
        env.insert("WINEGLASS_WINDOW_SCALE", settings.window_scale.to_string());
        env.insert("WINEGLASS_VSYNC", bool_arg(settings.vsync));
        env.insert("WINEGLASS_STATUS_BAR", bool_arg(settings.status));
        env.insert("WINEGLASS_CLOCK_24H", bool_arg(settings.clock24));
        if let Some(limit) = settings.startup_steps {
            ensure!(
                (1..=500_000_000).contains(&limit),
                "Startup budget must be 1 to 500000000 steps"
            );
            env.insert("WINEGLASS_STARTUP_STEP_LIMIT", limit.to_string());
        }
        if let Some(timeout) = settings.live_display_timeout_ms {
            ensure!(
                (250..=60_000).contains(&timeout),
                "Live display timeout must be 250 to 60000 ms"
            );
            env.insert("WINEGLASS_LIVE_DISPLAY_TIMEOUT_MS", timeout.to_string());
        }
        if settings.audio {
            env.insert("WINEGLASS_ENABLE_AUDIO", "1".into());
            if settings.wasapi && cfg!(windows) {
                env.insert("WINEGLASS_AUDIO_BACKEND", "wasapi".into());
            }
        }
        if settings.high_density {
            env.insert("WINEGLASS_GUEST_SCALE", "2".into());
        }
        if settings.maximized {
            env.insert("WINEGLASS_WINDOW_MAXIMIZED", "1".into());
        }
        match settings.network_mode {
            NetworkMode::Offline => {
                env.insert("WINEGLASS_OFFLINE", "1".into());
            }
            NetworkMode::ApprovedHosts => {
                ensure!(
                    (1..=32).contains(&settings.public_hosts.len()),
                    "Enter one to 32 approved public hosts"
                );
                for raw in &settings.public_hosts {
                    let host = normalize_host(raw)
                        .with_context(|| format!("Invalid public host: {raw}"))?;
                    args.push(format!("--allow-public-host={host}").into());
                }
            }
            NetworkMode::AllPublicHosts => {
                args.push("--allow-all-public-hosts".into());
            }
        }
        if settings.trace_rejected_shaders {
            env.insert("WINEGLASS_SHADER_DRAW_TRACE", "1".into());
        }
        if settings.experimental_wide_vulkan_batch && settings.experimental_vulkan_fbo {
            env.insert("WINEGLASS_EXPERIMENTAL_WIDE_VULKAN_BATCH", "1".into());
        }
        if settings.experimental_effect_performance {
            env.insert("WINEGLASS_FAST_SCALAR_FP_MEMORY", "1".into());
            env.insert("WINEGLASS_EXPERIMENTAL_INDEXED_ENDPOINT_CACHE", "1".into());
            if settings.experimental_vulkan_fbo {
                env.insert("WINEGLASS_EXPERIMENTAL_REUSE_EFFECT_READBACK", "1".into());
            }
        }
        if settings.experimental_fast_string_paths {
            env.insert("WINEGLASS_FAST_STRING_PATHS", "1".into());
        }
        if settings.experimental_fast_instruction_slice {
            env.insert("WINEGLASS_FAST_INSTRUCTION_SLICE", "1".into());
        }
        if settings.experimental_fast_cpu_pairs {
            env.insert("WINEGLASS_FAST_PAIR_PROBE", "1".into());
        }
        if settings.experimental_resident_plain && settings.experimental_resident_present {
            env.insert("WINEGLASS_EXPERIMENTAL_RESIDENT_PLAIN", "1".into());
        }
        if settings.experimental_resident_present {
            env.insert("WINEGLASS_EXPERIMENTAL_RESIDENT_PRESENT", "1".into());
        }
        if settings.experimental_vulkan_fbo {
            env.insert("WINEGLASS_VULKAN_FBO_PROBE", "1".into());
            env.insert("WINEGLASS_VULKAN_RESIDENT_EFFECT", "1".into());
        }
        if settings.experimental_sampled_uv_effects {
            env.insert("WINEGLASS_EXPERIMENTAL_SAMPLED_UV_EFFECTS", "1".into());
        }
        if settings.profile_guest_callbacks {
            env.insert("WINEGLASS_GUEST_CALLBACK_PROFILE", "1".into());
        }
        if settings.profile_asset_loading {
            env.insert("WINEGLASS_RESOURCE_PHASE_TRACE", "1".into());
        }
        if settings.debug_logging {
            env.extend(DIAGNOSTIC_ENV.into_iter().map(|name| (name, "1".into())));
        }
        Ok(Self { runtime, args, env })
    }

    pub fn arguments(&self) -> &[OsString] {
        &self.args
    }
    pub fn environment(&self) -> &BTreeMap<&'static str, String> {
        &self.env
    }

    pub fn command(&self) -> Command {
        let mut cmd = Command::new(&self.runtime);
        // Keep OS settings, but never inherit developer Wineglass flags, probes or networking toggles.
        for (key, _) in std::env::vars_os() {
            if key
                .to_string_lossy()
                .to_ascii_uppercase()
                .starts_with("WINEGLASS_")
            {
                cmd.env_remove(key);
            }
        }
        cmd.args(&self.args).envs(&self.env);
        cmd
    }

    pub fn spawn(&self) -> Result<Child> {
        self.command()
            .spawn()
            .context("Could not start the Wineglass runtime")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn public_hosts_allow_only_dns_names_and_optional_valid_ports() {
        assert_eq!(
            normalize_host("WWW.Example.Com.:80").as_deref(),
            Some("www.example.com:80")
        );
        for bad in [
            "https://example.com",
            "--allow-local-network",
            "::1",
            "localhost",
            "192.168.0.1",
            "foo.local",
            "example.com/path",
            "example.com:0",
            "a..com",
        ] {
            assert!(normalize_host(bad).is_none(), "{bad}");
        }
    }
    #[test]
    fn cpu_fast_paths_are_only_enabled_by_the_preview_profile() {
        let runtime = std::env::current_exe().unwrap();
        let ipa = std::env::temp_dir().join(format!(
            "wineglass-dispatch-launch-plan-{}-{}.ipa",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&ipa, []).unwrap();
        let normal = LaunchPlan::new(&runtime, &ipa, &Preferences::default());
        let preview: Preferences = serde_json::from_str(
            r#"{"experimental_fast_instruction_slice":true,"experimental_fast_string_paths":true}"#,
        )
        .unwrap();
        let fast = LaunchPlan::new(&runtime, &ipa, &preview);
        std::fs::remove_file(ipa).unwrap();
        let normal = normal.unwrap();
        let fast = fast.unwrap();
        assert_eq!(normal.arguments(), fast.arguments());
        assert!(!normal
            .environment()
            .contains_key("WINEGLASS_FAST_INSTRUCTION_SLICE"));
        assert!(!normal
            .environment()
            .contains_key("WINEGLASS_FAST_STRING_PATHS"));
        assert_eq!(
            fast.environment()
                .get("WINEGLASS_FAST_STRING_PATHS")
                .map(String::as_str),
            Some("1")
        );
        assert_eq!(
            fast.environment()
                .get("WINEGLASS_FAST_INSTRUCTION_SLICE")
                .map(String::as_str),
            Some("1")
        );
    }
}
