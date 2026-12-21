use std::path::Path;
use std::process::Command;

/// Resolve the build's source revision, shown in the About screen.
///
/// Order: explicit `WINEGLASS_COMMIT`, then CI's `GITHUB_SHA`, then `git`.
/// The value is shortened to 12 characters. A checkout with local changes gets
/// a `-dirty` suffix when the revision comes from git.
///
/// Also emits `WINEGLASS_BUILD_ID`: the build's date and time as
/// `YY-MMDD-HHMM` (10 digits, e.g. `26-1221-1348` for 21 Dec 2026, 13:48),
/// shown in Settings > About and logged by the shell at startup, so the user
/// can tell at a glance which build is running on the phone. Resolution is
/// one minute: builds made within the same minute share an ID.
fn main() {
    println!("cargo:rerun-if-env-changed=WINEGLASS_COMMIT");
    println!("cargo:rerun-if-env-changed=GITHUB_SHA");
    track_git_head();

    let env = |name: &str| {
        std::env::var(name)
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    };
    let commit = env("WINEGLASS_COMMIT")
        .or_else(|| env("GITHUB_SHA"))
        .map(|value| value.chars().take(12).collect::<String>())
        .or_else(git_revision);
    if let Some(commit) = &commit {
        println!("cargo:rustc-env=WINEGLASS_COMMIT={commit}");
    }

    println!(
        "cargo:rustc-env=WINEGLASS_BUILD_ID={}",
        build_timestamp_id()
    );
}

/// Build date/time as `YY-MMDD-HHMM` (e.g. `26-1221-1348`).
///
/// Prefers the host `date` command so local builds use the machine's local
/// timezone (CI runners report UTC). Falls back to computing UTC from the
/// unix time when `date` is missing or its output is not the expected shape.
fn build_timestamp_id() -> String {
    if let Ok(output) = Command::new("date").arg("+%y-%m%d-%H%M").output() {
        if output.status.success() {
            if let Ok(text) = String::from_utf8(output.stdout) {
                let candidate = text.trim();
                if is_timestamp_id(candidate) {
                    return candidate.to_owned();
                }
            }
        }
    }

    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|during| during.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    // Civil-from-days (Howard Hinnant's algorithm) for the UTC date.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    format!(
        "{:02}-{:02}{:02}-{:02}{:02}",
        year.rem_euclid(100),
        month,
        day,
        tod / 3_600,
        (tod % 3_600) / 60
    )
}

fn is_timestamp_id(candidate: &str) -> bool {
    let bytes = candidate.as_bytes();
    bytes.len() == 12
        && bytes[2] == b'-'
        && bytes[7] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| index == 2 || index == 7 || byte.is_ascii_digit())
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
