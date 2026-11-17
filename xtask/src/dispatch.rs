//! Dispatchers pre-wired in P0-01 so lane A never edits `xtask/` afterwards
//! (PLAN §10.2): each subcommand routes to a bin owned by a crate or a
//! `tools/` script, which the owning card fills in.

use std::ffi::OsString;
use std::path::Path;
use std::process::Command;

use crate::paths;

/// Regtest node control — P0-05: dispatches to tools/regtest/rl_env.py
/// (live controller + 4 smartnodes with a quorum; PLAN §9.3).
pub fn regtest(rest: &[String]) -> Result<(), String> {
    crate::regtest::run(rest)
}

/// Dispatch to a bin owned by another crate (gen-checkpoints → rl-spv,
/// gen-seeds → rl-p2p).
pub fn run_bin(crate_name: &str, bin: &str, rest: &[String]) -> Result<(), String> {
    let root = paths::repo_root()?;
    let mut cmd = Command::new("cargo");
    cmd.current_dir(&root)
        .arg("run")
        .arg("-p")
        .arg(crate_name)
        .arg("--bin")
        .arg(bin);
    // `--` separates cargo's own flags from the binary's arguments (P5-T2): without it a
    // forwarded flag like `ui_shots --screen` is parsed as a cargo option and rejected.
    // A trailing `--` with no following args is a valid no-op for the existing callers.
    cmd.arg("--");
    for a in rest {
        cmd.arg(a);
    }
    let st = cmd
        .status()
        .map_err(|e| format!("failed to run cargo: {e}"))?;
    if !st.success() {
        return Err(format!(
            "cargo run -p {crate_name} --bin {bin} exited non-zero"
        ));
    }
    Ok(())
}

/// §2.3 budget enforcement (`bench --check`) — P2-BENCH. `--check` is the
/// only subcommand (the phase-2 gate calls this with `&["--check"]`).
pub fn bench(rest: &[String]) -> Result<(), String> {
    crate::bench::run(rest)
}

/// Packaging — `dist linux` (P6-B1a) builds rl-gui + rl-cli with
/// `[profile.dist]` and packs them into an AppImage and a .deb under the
/// build dir's `dist/`; `dist windows` (P6-B1b) cross-builds them for
/// `x86_64-pc-windows-gnu` in WSL and packs a zip plus an NSIS installer
/// (PLAN §11 P6-B1).
pub fn dist(rest: &[String]) -> Result<(), String> {
    crate::dist::run(rest)
}

/// Appendix D upstream watchlist — P4-G-F8: diff Raptoreum Core
/// `develop` against the pinned 458a069 over the 22 consensus paths
/// (the verdict text is printed; the Ok is the phase-report row, on both
/// PASS and FLAG).
pub fn upstream_watch() -> Result<String, String> {
    crate::upstream::run()
}

/// Run a phase-gate suite script from tools/suites/ (created by the owning
/// card), with per-run env vars (`env`, applied for this run only — e.g.
/// `RL_ALLOW_MAINNET_SPEND=1` for the mainnet-spend run, P3-B5-2). Fail
/// closed: a missing script is an error (PLAN §9.5).
pub fn suite_env(rest: &[String], env: &[(String, String)]) -> Result<(), String> {
    let name = rest
        .first()
        .map(String::as_str)
        .ok_or("suite: missing name (e.g. fuzz-smoke, mainnet-ro)".to_string())?;
    if !is_safe_name(name) {
        return Err(format!("suite: name `{name}` may only contain [a-z0-9-]"));
    }
    let root = paths::repo_root()?;
    let script = root.join("tools").join("suites").join(format!("{name}.sh"));
    if !script.is_file() {
        return Err(format!(
            "suite {name}: not wired — expected tools/suites/{name}.sh (phase gates fail closed, PLAN §9.5)"
        ));
    }
    let mut cmd = Command::new("/bin/sh");
    for a in suite_argv(&script, rest) {
        cmd.arg(a);
    }
    cmd.current_dir(&root);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let st = cmd.status().map_err(|e| e.to_string())?;
    if !st.success() {
        return Err(format!("suite {name} failed"));
    }
    Ok(())
}

/// The argument vector the suite script runs with: the script path first,
/// then every argument after the suite name (`rest[0]` is the name itself),
/// unchanged and in order. P6-E5: `cargo xtask suite mainnet-ro --only sync`
/// must reach the script as `mainnet-ro.sh --only sync`, not silently run the
/// whole suite (`--selftest` / `--dry-run` the same).
fn suite_argv(script: &Path, rest: &[String]) -> Vec<OsString> {
    let mut argv = vec![script.as_os_str().to_os_string()];
    argv.extend(rest.iter().skip(1).map(|a| OsString::from(a.as_str())));
    argv
}

/// Run a phase-gate suite script with no extra environment.
pub fn suite(rest: &[String]) -> Result<(), String> {
    suite_env(rest, &[])
}

/// Headless GUI screenshots — P5-T2: dispatches to the rl-gui `ui_shots` bin
/// (`cargo run -p rl-gui --bin ui_shots [args]`). `--screen <name>` renders one
/// screen; no flag renders all. PNGs land in `ui-shots/` in the cargo build
/// dir (`target/` by default).
pub fn ui_shots(rest: &[String]) -> Result<(), String> {
    run_bin("rl-gui", "ui_shots", rest)
}

fn is_safe_name(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

#[cfg(test)]
mod tests {
    use super::suite_argv;
    use std::ffi::OsString;
    use std::path::Path;

    /// P6-E5: extra args after the name are forwarded verbatim and in order
    /// (`mainnet-ro --only sync` → script + `--only sync`).
    #[test]
    fn suite_forwards_extra_args_in_order() {
        let argv = suite_argv(
            Path::new("/x/mainnet-ro.sh"),
            &[
                "mainnet-ro".to_string(),
                "--only".to_string(),
                "sync".to_string(),
            ],
        );
        assert_eq!(
            argv,
            vec![
                OsString::from("/x/mainnet-ro.sh"),
                OsString::from("--only"),
                OsString::from("sync"),
            ]
        );
    }

    /// No extra args → the script only (the gate's existing call shape).
    #[test]
    fn suite_with_no_extra_args_is_script_only() {
        let argv = suite_argv(Path::new("/x/fuzz-smoke.sh"), &["fuzz-smoke".to_string()]);
        assert_eq!(argv, vec![OsString::from("/x/fuzz-smoke.sh")]);
    }
}
