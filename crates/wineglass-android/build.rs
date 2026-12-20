use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=WINEGLASS_COMMIT");
    println!("cargo:rerun-if-changed=../../.git/HEAD");
    let commit = std::env::var("WINEGLASS_COMMIT").ok().or_else(|| {
        Command::new("git")
            .args(["rev-parse", "--short=12", "HEAD"])
            .output()
            .ok()
            .filter(|output| output.status.success())
            .and_then(|output| String::from_utf8(output.stdout).ok())
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    });
    if let Some(commit) = commit {
        println!("cargo:rustc-env=WINEGLASS_COMMIT={commit}");
    }
}
