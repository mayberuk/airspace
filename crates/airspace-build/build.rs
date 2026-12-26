use std::env;
use std::path::Path;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=AIRSPACE_BUILD_COMMIT");
    let commit = env::var("AIRSPACE_BUILD_COMMIT")
        .ok()
        .map(|given| given.trim().to_owned())
        .filter(|given| !given.is_empty())
        .or_else(checked_out)
        .unwrap_or_else(|| "unknown".to_owned());
    println!("cargo:rustc-env=AIRSPACE_COMMIT={commit}");
    watch_head();
}

fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn checked_out() -> Option<String> {
    let head = git(&["rev-parse", "HEAD"])?;
    let changes = git(&["status", "--porcelain", "--untracked-files=no"])?;
    Some(if changes.is_empty() {
        head
    } else {
        head + "-dirty"
    })
}

// Paths come from git because `.git` is a file inside a worktree.
fn watch_head() {
    let Some(head) = git(&["rev-parse", "--git-path", "HEAD"]) else {
        return;
    };
    println!("cargo:rerun-if-changed={head}");
    let Some(path) = git(&["symbolic-ref", "-q", "HEAD"])
        .and_then(|name| git(&["rev-parse", "--git-path", &name]))
    else {
        return;
    };
    // Cargo reruns on every build for a missing path, and a packed ref has no file until the
    // next commit writes one into this folder.
    if let Some(existing) = Path::new(&path).ancestors().find(|path| path.exists()) {
        println!("cargo:rerun-if-changed={}", existing.display());
    }
}
