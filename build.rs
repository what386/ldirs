use std::{path::Path, process::Command};

fn git_output(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }

    String::from_utf8(output.stdout).ok()
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    let mut hash = None;
    if Path::new(".git").exists() {
        // Ask Git for the paths because linked worktrees store refs outside the checkout.
        if let Some(paths) = git_output(&[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "HEAD",
            "--git-path",
            "refs/heads",
            "--git-path",
            "packed-refs",
        ]) {
            for path in paths.lines().filter(|path| Path::new(path).exists()) {
                println!("cargo:rerun-if-changed={path}");
            }
        }

        hash = git_output(&["rev-parse", "--short", "HEAD"]);
    }

    let hash = hash.as_deref().map(str::trim).unwrap_or("unknown");
    println!("cargo:rustc-env=GIT_HASH={hash}");
}
