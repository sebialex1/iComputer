use std::path::Path;
use std::process::Command;

/// Resolve the build's source revision, shown in the About screen.
///
/// Order: explicit `WINEGLASS_COMMIT`, then CI's `GITHUB_SHA`, then `git`.
/// The value is shortened to 12 characters. A checkout with local changes gets
/// a `-dirty` suffix when the revision comes from git.
///
/// Also emits `WINEGLASS_BUILD_ID`: a short `XXXX-XXXX` code (8 uppercase
/// base36 characters, e.g. `D231-76HV`) shown in Settings > About and logged
/// by the shell at startup, so the user can tell at a glance which build is
/// running on the phone. It is derived from the full (untruncated) revision
/// plus the CI run number/id when present, so every CI build differs even on
/// the same commit; local builds without either get a timestamp salt, and
/// hot builds already pass a unique `hot-<epoch>` marker as
/// `WINEGLASS_COMMIT`.
fn main() {
    println!("cargo:rerun-if-env-changed=WINEGLASS_COMMIT");
    println!("cargo:rerun-if-env-changed=GITHUB_SHA");
    println!("cargo:rerun-if-env-changed=GITHUB_RUN_NUMBER");
    println!("cargo:rerun-if-env-changed=GITHUB_RUN_ATTEMPT");
    println!("cargo:rerun-if-env-changed=GITHUB_RUN_ID");
    track_git_head();

    let env = |name: &str| {
        std::env::var(name)
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    };
    let explicit = env("WINEGLASS_COMMIT");
    let github_sha = env("GITHUB_SHA");
    let run_number = env("GITHUB_RUN_NUMBER");
    let run_attempt = env("GITHUB_RUN_ATTEMPT");
    let run_id = env("GITHUB_RUN_ID");

    let commit = explicit
        .clone()
        .or_else(|| github_sha.clone())
        .map(|value| value.chars().take(12).collect::<String>())
        .or_else(git_revision);
    if let Some(commit) = &commit {
        println!("cargo:rustc-env=WINEGLASS_COMMIT={commit}");
    }

    // Seed from the full values (not the 12-char truncation, which would eat
    // the uniqueness of hot-<epoch> markers and full SHAs).
    let mut seed = String::new();
    for part in [&explicit, &github_sha, &run_number, &run_attempt, &run_id] {
        if let Some(value) = part {
            seed.push_str(value);
            seed.push('\0');
        }
    }
    if let Some(commit) = &commit {
        seed.push_str(commit);
        seed.push('\0');
    }
    // No CI run identity and no explicit marker: salt with the build time so
    // successive local builds still get different IDs.
    let has_unique_source = explicit.is_some() || run_id.is_some() || run_number.is_some();
    if !has_unique_source {
        if let Ok(during) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
            seed.push_str(&during.as_millis().to_string());
        }
    }
    println!(
        "cargo:rustc-env=WINEGLASS_BUILD_ID={}",
        short_build_id(&seed)
    );
}

/// FNV-1a 64-bit over `seed`, splitmix64-finalised, encoded as 8 uppercase
/// base36 characters split `XXXX-XXXX` (e.g. `D231-76HV`).
fn short_build_id(seed: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in seed.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let mut z = hash ^ 0x9e37_79b9_7f4a_7c15;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^= z >> 31;

    const ALPHABET: &[u8; 36] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let mut chars = [b'0'; 8];
    let mut n = z;
    for slot in chars.iter_mut().rev() {
        *slot = ALPHABET[(n % 36) as usize];
        n /= 36;
    }
    format!(
        "{}-{}",
        std::str::from_utf8(&chars[..4]).unwrap_or("0000"),
        std::str::from_utf8(&chars[4..]).unwrap_or("0000")
    )
}

fn git(args: &[&str]) -> Option<String> {
    Command::new("git")
        .args(args)
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
}

fn git_revision() -> Option<String> {
    let revision = git(&["rev-parse", "--short=12", "HEAD"])?.trim().to_owned();
    if revision.is_empty() {
        return None;
    }
    let dirty = git(&["status", "--porcelain", "--untracked-files=no"])
        .map(|status| !status.trim().is_empty())
        .unwrap_or(false);
    Some(if dirty { format!("{revision}-dirty") } else { revision })
}

/// Re-run when HEAD moves, including a new commit on the same branch (HEAD
/// itself only changes on checkout; the branch ref file changes on commit).
fn track_git_head() {
    let git_dir = Path::new("../../.git");
    println!("cargo:rerun-if-changed=../../.git/HEAD");
    println!("cargo:rerun-if-changed=../../.git/index");
    if let Ok(head) = std::fs::read_to_string(git_dir.join("HEAD")) {
        if let Some(reference) = head.trim().strip_prefix("ref: ") {
            println!("cargo:rerun-if-changed=../../.git/{reference}");
        }
    }
}
