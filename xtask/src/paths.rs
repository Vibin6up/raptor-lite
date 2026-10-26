//! Workspace-root discovery and git helpers.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Walk up from the current directory to the workspace root (the directory
/// whose Cargo.toml has a `[workspace]` section).
pub fn repo_root() -> Result<PathBuf, String> {
    let start = std::env::current_dir().map_err(|e| format!("current_dir: {e}"))?;
    let mut dir = start.clone();
    loop {
        let ct = dir.join("Cargo.toml");
        if ct.is_file()
            && let Ok(text) = std::fs::read_to_string(&ct)
            && text.contains("[workspace]")
        {
            return dir.canonicalize().map_err(|e| format!("canonicalize: {e}"));
        }
        if !dir.pop() {
            return Err(format!(
                "could not find a workspace root above {}",
                start.display()
            ));
        }
    }
}

/// Run `git -C <root> <args>`; return stdout, or an error with stderr.
pub fn git(root: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .map_err(|e| format!("failed to run git: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(format!("git {} failed: {stderr}", args.join(" ")));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}
