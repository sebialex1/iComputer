use std::path::Path;
use std::process::Command;

/// Resolve the build's source revision, shown in the About screen.
///
/// Order: explicit `WINEGLASS_COMMIT`, then CI's `GITHUB_SHA`, then `git`.
/// The value is shortened to 12 characters. A checkout with local changes gets
/// a `-dirty` suffix when the revision comes from git.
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
    if let Some(commit) = commit {
        println!("cargo:rustc-env=WINEGLASS_COMMIT={commit}");
    }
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
